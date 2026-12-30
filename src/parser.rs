//! Code parser using tree-sitter for multi-language support.

use crate::config::Language;
use anyhow::{Result, anyhow};
use std::collections::HashMap;
use std::path::Path;
use tree_sitter::{Parser, Tree};

/// Function/method parameter
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct Parameter {
    pub name: String,
    pub param_type: Option<String>,
    pub default_value: Option<String>,
    pub start_col: usize,
    pub end_col: usize,
}

/// Decorator/attribute on a code element
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct Decorator {
    pub name: String,
    pub arguments: Vec<String>,
    pub start_line: usize,
    pub end_line: usize,
}

/// HTTP method for route handlers
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Options,
    Head,
}

#[allow(dead_code)]
impl HttpMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
            HttpMethod::Delete => "DELETE",
            HttpMethod::Patch => "PATCH",
            HttpMethod::Options => "OPTIONS",
            HttpMethod::Head => "HEAD",
        }
    }
}

/// Framework-specific role classification
#[derive(Debug, Clone, PartialEq)]
pub enum FrameworkRole {
    Controller,
    Service,
    Repository,
    Route { method: HttpMethod, path: String },
    Entity,
    Module,
    Middleware,
    Guard,
    Pipe,
}

#[allow(dead_code)]
impl FrameworkRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            FrameworkRole::Controller => "CONTROLLER",
            FrameworkRole::Service => "SERVICE",
            FrameworkRole::Repository => "REPOSITORY",
            FrameworkRole::Route { .. } => "ROUTE",
            FrameworkRole::Entity => "ENTITY",
            FrameworkRole::Module => "MODULE",
            FrameworkRole::Middleware => "MIDDLEWARE",
            FrameworkRole::Guard => "GUARD",
            FrameworkRole::Pipe => "PIPE",
        }
    }
}

/// Parsed code element
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CodeElement {
    pub name: String,
    pub kind: ElementKind,
    pub start_line: usize,
    pub end_line: usize,
    pub parent: Option<String>,
    #[allow(dead_code)]
    pub references: Vec<String>,

    // Extended fields for semantic analysis
    pub start_col: usize,
    pub end_col: usize,
    pub parameters: Vec<Parameter>,
    pub return_type: Option<String>,
    pub decorators: Vec<Decorator>,
    pub framework_role: Option<FrameworkRole>,
    pub signature: Option<String>,
}

impl Default for CodeElement {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: ElementKind::Function,
            start_line: 0,
            end_line: 0,
            parent: None,
            references: Vec::new(),
            start_col: 0,
            end_col: 0,
            parameters: Vec::new(),
            return_type: None,
            decorators: Vec::new(),
            framework_role: None,
            signature: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum ElementKind {
    File,
    Class,
    Function,
    Method,
    Import,
    Variable,
    Interface,
    Struct,
    Enum,
    // Framework-aware types
    Controller,
    Service,
    Repository,
    Route,
    Type,
}

impl ElementKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ElementKind::File => "FILE",
            ElementKind::Class => "CLASS",
            ElementKind::Function => "FUNCTION",
            ElementKind::Method => "METHOD",
            ElementKind::Import => "IMPORT",
            ElementKind::Variable => "VARIABLE",
            ElementKind::Interface => "INTERFACE",
            ElementKind::Struct => "STRUCT",
            ElementKind::Enum => "ENUM",
            ElementKind::Controller => "CONTROLLER",
            ElementKind::Service => "SERVICE",
            ElementKind::Repository => "REPOSITORY",
            ElementKind::Route => "ROUTE",
            ElementKind::Type => "TYPE",
        }
    }
}

/// Result of parsing a file
/// One call site: who calls what, where, and the positional arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSite {
    /// Enclosing function name, or the file path for a module-level call.
    pub caller: String,
    /// Called-function expression text (e.g. `db.execute`).
    pub callee: String,
    /// 1-indexed line of the call.
    pub line: usize,
    /// One entry per positional argument, in source order: the argument's
    /// identifier, the base identifier of an attribute/subscript, or `""`
    /// for a non-identifier argument. Empty = no args / unpopulated language.
    pub args: Vec<String>,
}

impl CallSite {
    /// Construct a call site with captured positional arguments.
    /// Test-only constructor with no captured arguments.
    #[cfg(test)]
    pub fn new(caller: String, callee: String, line: usize) -> Self {
        CallSite::with_args(caller, callee, line, Vec::new())
    }

    pub fn with_args(caller: String, callee: String, line: usize, args: Vec<String>) -> Self {
        CallSite {
            caller,
            callee,
            line,
            args,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParseResult {
    pub file_path: String,
    #[allow(dead_code)]
    pub language: Language, // Stored for future use (e.g., language-specific processing)
    pub elements: Vec<CodeElement>,
    pub imports: Vec<String>,
    pub calls: Vec<CallSite>, // per-call: caller, callee, line, positional arg identifiers
}

pub struct CodeParser {
    parsers: HashMap<Language, Parser>,
}

impl CodeParser {
    /// Construct an empty parser. Grammars are lazily attached the first time
    /// a file of that language is parsed — see `ensure_parser`. This avoids
    /// paying the cost of loading 21 tree-sitter grammars when the project
    /// only uses two or three languages.
    pub fn new() -> Self {
        Self {
            parsers: HashMap::new(),
        }
    }

    /// Legacy eager init — kept for tests that exercise every grammar at once.
    #[cfg(test)]
    pub fn new_eager() -> Self {
        let mut parsers = HashMap::new();

        // Initialize Python parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Python, parser);
        }

        // Initialize JavaScript parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_javascript::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::JavaScript, parser);
        }

        // Initialize TypeScript parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .is_ok()
        {
            parsers.insert(Language::TypeScript, parser);
        }

        // Initialize TSX parser (TypeScript + JSX)
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TSX.into())
            .is_ok()
        {
            parsers.insert(Language::Tsx, parser);
        }

        // Initialize Rust parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Rust, parser);
        }

        // Initialize Go parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Go, parser);
        }

        // Initialize PHP parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_php::LANGUAGE_PHP.into())
            .is_ok()
        {
            parsers.insert(Language::Php, parser);
        }

        // Initialize C# parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::CSharp, parser);
        }

        // Initialize Java parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_java::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Java, parser);
        }

        // Initialize C parser
        let mut parser = Parser::new();
        if parser.set_language(&tree_sitter_c::LANGUAGE.into()).is_ok() {
            parsers.insert(Language::C, parser);
        }

        // Initialize C++ parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_cpp::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Cpp, parser);
        }

        // Initialize Ruby parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_ruby::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Ruby, parser);
        }

        // Initialize Bash parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_bash::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Bash, parser);
        }

        // Initialize Haskell parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_haskell::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Haskell, parser);
        }

        // Initialize Julia parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_julia::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Julia, parser);
        }

        // Initialize Elixir parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_elixir::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Elixir, parser);
        }

        // Initialize Swift parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_swift::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Swift, parser);
        }

        // Initialize Lua parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_lua::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Lua, parser);
        }

        // Initialize Dart parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_dart::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Dart, parser);
        }

        // Initialize Scala parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_scala::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Scala, parser);
        }

        // Initialize Zig parser
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_zig::LANGUAGE.into())
            .is_ok()
        {
            parsers.insert(Language::Zig, parser);
        }

        Self { parsers }
    }

    /// Lazily attach the tree-sitter grammar for `language` to this parser.
    /// Returns false if the grammar failed to bind (shouldn't happen — every
    /// language in `Language::is_supported` has a matching crate in Cargo.toml).
    fn ensure_parser(&mut self, language: Language) -> bool {
        if self.parsers.contains_key(&language) {
            return true;
        }
        let mut parser = Parser::new();
        let lang_fn = match language {
            Language::Python => tree_sitter_python::LANGUAGE.into(),
            Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Language::Rust => tree_sitter_rust::LANGUAGE.into(),
            Language::Go => tree_sitter_go::LANGUAGE.into(),
            Language::Php => tree_sitter_php::LANGUAGE_PHP.into(),
            Language::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            Language::Java => tree_sitter_java::LANGUAGE.into(),
            Language::C => tree_sitter_c::LANGUAGE.into(),
            Language::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Language::Ruby => tree_sitter_ruby::LANGUAGE.into(),
            Language::Bash => tree_sitter_bash::LANGUAGE.into(),
            Language::Haskell => tree_sitter_haskell::LANGUAGE.into(),
            Language::Julia => tree_sitter_julia::LANGUAGE.into(),
            Language::Elixir => tree_sitter_elixir::LANGUAGE.into(),
            Language::Swift => tree_sitter_swift::LANGUAGE.into(),
            Language::Lua => tree_sitter_lua::LANGUAGE.into(),
            Language::Dart => tree_sitter_dart::LANGUAGE.into(),
            Language::Scala => tree_sitter_scala::LANGUAGE.into(),
            Language::Zig => tree_sitter_zig::LANGUAGE.into(),
            // Astro has no tree-sitter grammar wired in — handled via the
            // file-only fast path in `parse()`, never reaches this match.
            Language::Astro => return false,
            Language::Unknown => return false,
        };
        if parser.set_language(&lang_fn).is_ok() {
            self.parsers.insert(language, parser);
            true
        } else {
            false
        }
    }

    /// Parse a source file
    pub fn parse(&mut self, path: &Path, content: &str) -> Result<ParseResult> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let language = Language::from_extension(ext);

        if !language.is_supported() {
            return Err(anyhow!("Unsupported language: {}", ext));
        }

        // Astro has no tree-sitter grammar in this build — emit a minimal
        // file-only ParseResult so the file shows up in the graph. Route
        // emission for `.astro` under pages/ happens in graph_builder.build.
        if matches!(language, Language::Astro) {
            let file_path = normalize_file_path(path);
            let line_count = content.lines().count();
            let mut elements = Vec::new();
            elements.push(CodeElement {
                name: file_path.clone(),
                kind: ElementKind::File,
                start_line: 0,
                end_line: line_count.saturating_sub(1),
                parent: None,
                ..Default::default()
            });
            return Ok(ParseResult {
                file_path,
                language,
                elements,
                imports: Vec::new(),
                calls: Vec::new(),
            });
        }

        if !self.ensure_parser(language) {
            return Err(anyhow!("Parser not available for {:?}", language));
        }
        let parser = self
            .parsers
            .get_mut(&language)
            .ok_or_else(|| anyhow!("Parser not initialized for {:?}", language))?;

        // Always do a full parse. tree-sitter's incremental re-parse requires
        // the caller to first apply the corresponding InputEdit(s) to the old
        // tree via Tree::edit(); passing an *unedited* old tree (as the prior
        // code did) leaves stale byte offsets and yields a corrupted parse that
        // silently drops nodes — e.g. calls on the right-hand side of `const`
        // bindings went missing on every re-index. A full parse is correct and
        // the cost is negligible for single-file re-parses.
        let tree = parser
            .parse(content, None)
            .ok_or_else(|| anyhow!("Failed to parse file"))?;

        // Normalise path to project-relative form so the same physical file
        // never enters the graph twice (once as `./src/foo.rs` from the
        // watcher and once as `/abs/path/src/foo.rs` from CLI tools).
        // If the path is absolute and falls under the current_dir, strip
        // the prefix and prepend `./`; otherwise pass it through unchanged.
        let file_path = normalize_file_path(path);

        match language {
            Language::Python => self.extract_python(&tree, content, &file_path),
            Language::JavaScript | Language::TypeScript | Language::Tsx => {
                self.extract_js(&tree, content, &file_path, language)
            }
            Language::Rust => self.extract_rust(&tree, content, &file_path),
            Language::Go => self.extract_go(&tree, content, &file_path),
            Language::Php => self.extract_php(&tree, content, &file_path),
            Language::CSharp => self.extract_csharp(&tree, content, &file_path),
            Language::Java => self.extract_java(&tree, content, &file_path),
            Language::C => self.extract_c(&tree, content, &file_path),
            Language::Cpp => self.extract_cpp(&tree, content, &file_path),
            Language::Ruby => self.extract_ruby(&tree, content, &file_path),
            Language::Bash => self.extract_bash(&tree, content, &file_path),
            Language::Haskell => self.extract_haskell(&tree, content, &file_path),
            Language::Julia => self.extract_julia(&tree, content, &file_path),
            Language::Elixir => self.extract_elixir(&tree, content, &file_path),
            Language::Swift => self.extract_swift(&tree, content, &file_path),
            Language::Lua => self.extract_lua(&tree, content, &file_path),
            Language::Dart => self.extract_dart(&tree, content, &file_path),
            Language::Scala => self.extract_scala(&tree, content, &file_path),
            Language::Zig => self.extract_zig(&tree, content, &file_path),
            // Astro is handled earlier via the file-only fast path; the
            // tree-sitter call above is skipped, so this arm is unreachable.
            Language::Astro => unreachable!("Astro handled before tree-sitter parse"),
            Language::Unknown => Err(anyhow!("Unknown language")),
        }
    }

    fn extract_python(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        // Add file as root element
        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_python_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Python,
            elements,
            imports,
            calls,
        })
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    fn walk_python_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            let kind = node.kind();

            match kind {
                "function_definition" | "async_function_definition" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        // Decorators (when the fn sits inside a
                        // `decorated_definition`) let FastAPI/Flask route
                        // handlers become ROUTE nodes, so `code_route_trace`
                        // can trace them like JS/TS routes.
                        let decorators = self.extract_decorators(&node, source);
                        let framework_role = self.classify_by_decorators(&decorators);
                        let elem_kind =
                            if matches!(framework_role, Some(FrameworkRole::Route { .. })) {
                                ElementKind::Route
                            } else if parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            };

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            decorators,
                            framework_role,
                            parameters: self.extract_parameters(&node, source),
                            ..Default::default()
                        });

                        // Walk children with this function as parent
                        if cursor.goto_first_child() {
                            self.walk_python_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "class_definition" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Class,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });

                        // Emit EXTENDS edges for each base class in the argument_list.
                        // Python: class Dog(Animal, Mixin): → `superclasses` field → argument_list
                        if let Some(bases_node) = node.child_by_field_name("superclasses") {
                            let mut bc = bases_node.walk();
                            if bc.goto_first_child() {
                                loop {
                                    let base = bc.node();
                                    if base.kind() == "identifier" {
                                        let base_name = self.node_text(&base, source);
                                        elements.push(CodeElement {
                                            name: format!("{}::extends::{}", name, base_name),
                                            kind: ElementKind::Type,
                                            start_line: node.start_position().row,
                                            end_line: node.end_position().row,
                                            parent: Some(name.clone()),
                                            references: vec![base_name],
                                            ..Default::default()
                                        });
                                    }
                                    if !bc.goto_next_sibling() {
                                        break;
                                    }
                                }
                            }
                        }

                        // Walk children with this class as parent
                        if cursor.goto_first_child() {
                            self.walk_python_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "import_statement" | "import_from_statement" => {
                    let import_text = self.node_text(&node, source);
                    imports.push(import_text);
                }
                "call" => {
                    if let Some(func_node) = node.child_by_field_name("function") {
                        let callee = self.node_text(&func_node, source);
                        let caller = parent.unwrap_or(file_path).to_string();
                        let args = match node.child_by_field_name("arguments") {
                            Some(args_node) => self.collect_arg_identifiers(&args_node, source),
                            None => Vec::new(),
                        };
                        calls.push(CallSite {
                            caller,
                            callee,
                            line: node.start_position().row + 1,
                            args,
                        });
                    }
                }
                _ => {}
            }

            // Continue traversal
            if cursor.goto_first_child() {
                self.walk_python_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }

            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }

    fn extract_js(
        &self,
        tree: &Tree,
        source: &str,
        file_path: &str,
        language: Language,
    ) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        // Pre-scan: collect identifier names assigned to Hono/Express/Fastify
        // instances. This lets `detect_js_route_call` recognise routers whose
        // variable names don't end in "app"/"router" (e.g. `const auth =
        // new Hono(); auth.get(...)`). Cheap text scan — avoids a second AST
        // walk for what is ultimately a small set of patterns.
        let router_recvs = collect_router_receivers(source);

        self.walk_js_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
            &router_recvs,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language,
            elements,
            imports,
            calls,
        })
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    fn walk_js_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
        router_recvs: &std::collections::HashSet<String>,
    ) {
        loop {
            let node = cursor.node();
            let kind = node.kind();

            match kind {
                "function_declaration" => {
                    let name = node
                        .child_by_field_name("name")
                        .map(|n| self.node_text(&n, source))
                        .unwrap_or_else(|| "anonymous".to_string());

                    // Extract parameters and return type
                    let parameters = self.extract_parameters(&node, source);
                    let return_type = self.extract_return_type(&node, source);
                    let signature =
                        self.build_signature(&name, &parameters, return_type.as_deref());

                    elements.push(CodeElement {
                        name: name.clone(),
                        kind: ElementKind::Function,
                        start_line: node.start_position().row,
                        end_line: node.end_position().row,
                        start_col: node.start_position().column,
                        end_col: node.end_position().column,
                        parent: parent.map(String::from),
                        parameters,
                        return_type,
                        signature: Some(signature),
                        ..Default::default()
                    });

                    // Recurse into function body for calls
                    if cursor.goto_first_child() {
                        self.walk_js_node(
                            cursor,
                            source,
                            file_path,
                            elements,
                            imports,
                            calls,
                            Some(&name),
                            router_recvs,
                        );
                        cursor.goto_parent();
                    }
                    if cursor.goto_next_sibling() {
                        continue;
                    }
                    return;
                }
                // Handle: const Component = () => ... or const handler = function() ...
                "lexical_declaration" | "variable_declaration" => {
                    // Find variable_declarator children
                    for i in 0..node.child_count() {
                        if let Some(declarator) = node.child(i as u32)
                            && declarator.kind() == "variable_declarator"
                        {
                            let var_name = declarator
                                .child_by_field_name("name")
                                .map(|n| self.node_text(&n, source));
                            let value = declarator.child_by_field_name("value");

                            if let (Some(name), Some(val)) = (var_name, value) {
                                let val_kind = val.kind();
                                // CommonJS / dynamic ESM: `const x = require('m')`
                                // or `const x = await import('m')`. The
                                // outer lexical_declaration arm short-circuits
                                // generic descent (to avoid duplicate calls),
                                // so we scan for require/import here while
                                // we still have the declarator value in hand.
                                self.collect_js_require_imports(&val, source, imports);

                                // Arrow function or function expression
                                if val_kind == "arrow_function"
                                    || val_kind == "function"
                                    || val_kind == "function_expression"
                                {
                                    elements.push(CodeElement {
                                        name: name.clone(),
                                        kind: ElementKind::Function,
                                        start_line: node.start_position().row,
                                        end_line: node.end_position().row,
                                        parent: parent.map(String::from),
                                        ..Default::default()
                                    });

                                    // Recurse into function body for calls and JSX
                                    let mut val_cursor = val.walk();
                                    self.walk_js_node(
                                        &mut val_cursor,
                                        source,
                                        file_path,
                                        elements,
                                        imports,
                                        calls,
                                        Some(&name),
                                        router_recvs,
                                    );
                                } else {
                                    // Non-function initializer (e.g.
                                    // `const tokens = await svc.method(...)`).
                                    // The loop bottom skips the generic child
                                    // recursion to avoid duplicate edges, so we
                                    // must walk the initializer here or every
                                    // call on the right-hand side of a
                                    // const/let/var binding is lost. Attribute
                                    // those calls to the current parent (the
                                    // enclosing function/method), not a new one.
                                    let mut val_cursor = val.walk();
                                    self.walk_js_node(
                                        &mut val_cursor,
                                        source,
                                        file_path,
                                        elements,
                                        imports,
                                        calls,
                                        parent,
                                        router_recvs,
                                    );
                                }
                            }
                        }
                    }
                    // The loop above already walked all function-valued declarators with the
                    // correct parent. Skip the generic child recursion at the loop bottom so
                    // those same children are not visited a second time (which would emit
                    // duplicate call edges attributed to the wrong outer parent).
                    if cursor.goto_next_sibling() {
                        continue;
                    }
                    return;
                }
                // JSX element usage: <Component /> or <Component>...</Component>
                "jsx_element" | "jsx_self_closing_element" => {
                    // Get opening element or self-closing element name
                    let tag_name = if kind == "jsx_self_closing_element" {
                        node.child_by_field_name("name")
                            .map(|n| self.node_text(&n, source))
                    } else {
                        // jsx_element has jsx_opening_element as first child
                        node.child(0).and_then(|opening| {
                            opening
                                .child_by_field_name("name")
                                .map(|n| self.node_text(&n, source))
                        })
                    };

                    if let Some(tag) = tag_name {
                        // Only track PascalCase (React components), not lowercase (HTML elements)
                        if tag
                            .chars()
                            .next()
                            .map(|c| c.is_uppercase())
                            .unwrap_or(false)
                        {
                            let caller = parent.unwrap_or(file_path).to_string();
                            calls.push(CallSite::with_args(
                                caller,
                                tag,
                                node.start_position().row + 1,
                                self.call_args_of(&node, source),
                            ));
                        }
                    }
                }
                "class_declaration" | "class_expression" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);

                        // Extract decorators for the class
                        let decorators = self.extract_decorators(&node, source);
                        let framework_role = self.classify_by_decorators(&decorators);

                        // Determine element kind based on decorators
                        let elem_kind = match &framework_role {
                            Some(FrameworkRole::Controller) => ElementKind::Controller,
                            Some(FrameworkRole::Service) => ElementKind::Service,
                            Some(FrameworkRole::Repository) => ElementKind::Repository,
                            _ => ElementKind::Class,
                        };

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            start_col: node.start_position().column,
                            end_col: node.end_position().column,
                            parent: parent.map(String::from),
                            decorators,
                            framework_role,
                            ..Default::default()
                        });

                        // Walk class_heritage child to extract extends/implements.
                        // JS:  class_heritage → `extends` keyword + identifier
                        // TS:  class_heritage → extends_clause (field `value`) + implements_clause
                        for i in 0..node.child_count() {
                            if let Some(child) = node.child(i as u32)
                                && child.kind() == "class_heritage"
                            {
                                self.extract_js_heritage(&child, source, &name, elements);
                            }
                        }

                        if cursor.goto_first_child() {
                            self.walk_js_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                                router_recvs,
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "method_definition" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);

                        // Extract decorators, parameters, and return type
                        let decorators = self.extract_decorators(&node, source);
                        let framework_role = self.classify_by_decorators(&decorators);
                        let parameters = self.extract_parameters(&node, source);
                        let return_type = self.extract_return_type(&node, source);
                        let signature =
                            self.build_signature(&name, &parameters, return_type.as_deref());

                        // Determine element kind based on decorators
                        let elem_kind = match &framework_role {
                            Some(FrameworkRole::Route { .. }) => ElementKind::Route,
                            _ => ElementKind::Method,
                        };

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            start_col: node.start_position().column,
                            end_col: node.end_position().column,
                            parent: parent.map(String::from),
                            decorators,
                            framework_role,
                            parameters,
                            return_type,
                            signature: Some(signature),
                            ..Default::default()
                        });

                        // Recurse into method body with the METHOD as parent so
                        // calls inside it get attributed method-level. Without
                        // this, the bottom generic recursion uses the class
                        // name as parent → calls show up as "ClassName calls X"
                        // instead of "methodName calls X".
                        if cursor.goto_first_child() {
                            self.walk_js_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                                router_recvs,
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "import_statement" => {
                    imports.push(self.node_text(&node, source));
                }
                "call_expression" => {
                    if let Some(func_node) = node.child_by_field_name("function") {
                        let callee = self.node_text(&func_node, source);
                        let caller = parent.unwrap_or(file_path).to_string();
                        let args = match node.child_by_field_name("arguments") {
                            Some(args_node) => self.collect_arg_identifiers(&args_node, source),
                            None => Vec::new(),
                        };
                        calls.push(CallSite {
                            caller,
                            callee: callee.clone(),
                            line: node.start_position().row + 1,
                            args,
                        });

                        // CommonJS / dynamic ESM: `require('x')` and `import('x')`
                        // are call-expressions, not import_statements. Record
                        // the string-literal argument so the dependency diagram
                        // sees them as IMPORTS edges. Field name "arguments"
                        // varies across tree-sitter-javascript versions, so
                        // we fall back to a positional child scan.
                        if callee == "require" || callee == "import" {
                            let args_node = node.child_by_field_name("arguments").or_else(|| {
                                let mut found = None;
                                let mut nc = node.walk();
                                if nc.goto_first_child() {
                                    loop {
                                        if nc.node().kind() == "arguments" {
                                            found = Some(nc.node());
                                            break;
                                        }
                                        if !nc.goto_next_sibling() {
                                            break;
                                        }
                                    }
                                }
                                found
                            });
                            if let Some(args) = args_node {
                                let mut c = args.walk();
                                if c.goto_first_child() {
                                    loop {
                                        let n = c.node();
                                        if n.is_named() {
                                            let raw = self.node_text(&n, source);
                                            let trimmed = raw
                                                .trim_start_matches(['"', '\'', '`'])
                                                .trim_end_matches(['"', '\'', '`'])
                                                .to_string();
                                            if !trimmed.is_empty()
                                                && !trimmed.contains(['{', '}', '$'])
                                            {
                                                imports.push(trimmed);
                                            }
                                            break;
                                        }
                                        if !c.goto_next_sibling() {
                                            break;
                                        }
                                    }
                                }
                            }
                        }

                        // Hono/Express/Fastify pattern: `app.get('/x', handler)`
                        // — emit a synthetic Route element so render_route_map
                        // has something to render. Detection runs only on
                        // member-expression callees where the verb maps to a
                        // known HTTP method; everything else is a normal call.
                        if let Some(route) = self.detect_js_route_call(&node, source, router_recvs)
                        {
                            let (method, path, handler_name) = route;
                            let route_name = format!("{} {}", method.as_str(), path);
                            elements.push(CodeElement {
                                name: route_name,
                                kind: ElementKind::Route,
                                start_line: node.start_position().row,
                                end_line: node.end_position().row,
                                start_col: node.start_position().column,
                                end_col: node.end_position().column,
                                parent: parent.map(String::from),
                                framework_role: Some(FrameworkRole::Route {
                                    method,
                                    path: path.clone(),
                                }),
                                // references[0] tells graph_builder which fn
                                // to point HANDLES_ROUTE at. Empty = file-level.
                                references: vec![handler_name.unwrap_or_default()],
                                ..Default::default()
                            });
                        }
                    }
                }
                "new_expression" => {
                    if let Some(ctor_node) = node.child_by_field_name("constructor") {
                        let callee = self.node_text(&ctor_node, source);
                        let caller = parent.unwrap_or(file_path).to_string();
                        let args = match node.child_by_field_name("arguments") {
                            Some(args_node) => self.collect_arg_identifiers(&args_node, source),
                            None => Vec::new(),
                        };
                        calls.push(CallSite {
                            caller,
                            callee,
                            line: node.start_position().row + 1,
                            args,
                        });
                    }
                }
                _ => {}
            }

            if cursor.goto_first_child() {
                self.walk_js_node(
                    cursor,
                    source,
                    file_path,
                    elements,
                    imports,
                    calls,
                    parent,
                    router_recvs,
                );
                cursor.goto_parent();
            }

            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }

    fn extract_rust(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_rust_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
            None,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Rust,
            elements,
            imports,
            calls,
        })
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    fn walk_rust_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        // `parent` is the *class context* for ElementKind tagging (impl/struct
        // name) — used to decide if a function_item is a Function or a Method.
        parent: Option<&str>,
        // `caller_fn` is the *nearest enclosing function* — used to attribute
        // call_expression / macro_invocation to the function that contains
        // them. Without this, calls inside `impl Foo { fn bar() { baz() } }`
        // get attributed to "Foo" (the impl) instead of "bar" (the method),
        // because the impl_item recursion only passed the impl name down.
        caller_fn: Option<&str>,
        // `self_ctx` is the enclosing impl/struct name used purely for
        // resolving `self.X()` and `Self::X()` calls. Unlike `parent`, it
        // survives recursion into function bodies — `parent` has to reset to
        // None so nested fns aren't tagged as methods, but `self.x()` inside
        // those fns still resolves to the outer impl.
        self_ctx: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            let kind = node.kind();

            match kind {
                "function_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let elem_kind = if parent.is_some() {
                            ElementKind::Method
                        } else {
                            ElementKind::Function
                        };

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });

                        // Recurse into the function body with this fn as the
                        // caller context. parent (class context) resets to
                        // None — anything inside a fn body is no longer in
                        // class scope, so a nested fn shouldn't be tagged as
                        // a Method of this fn.
                        if cursor.goto_first_child() {
                            self.walk_rust_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                None,
                                Some(&name),
                                self_ctx,
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "struct_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);

                        elements.push(CodeElement {
                            name,
                            kind: ElementKind::Struct,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                    }
                }
                "enum_item" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);

                        elements.push(CodeElement {
                            name,
                            kind: ElementKind::Enum,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                    }
                }
                "impl_item" => {
                    // Get the type being implemented
                    if let Some(type_node) = node.child_by_field_name("type") {
                        let impl_name = self.node_text(&type_node, source);

                        // Check for trait impl: impl Trait for Type
                        // Record as a reference (not a call) so it becomes an IMPLEMENTS edge
                        if let Some(trait_node) = node.child_by_field_name("trait") {
                            let trait_name = self.node_text(&trait_node, source);
                            // Store with trait:: prefix so graph builder creates IMPLEMENTS edge
                            elements.push(CodeElement {
                                name: format!("{}::impl::{}", impl_name, trait_name),
                                kind: ElementKind::Type,
                                start_line: node.start_position().row,
                                end_line: node.end_position().row,
                                parent: Some(impl_name.clone()),
                                references: vec![trait_name],
                                ..Default::default()
                            });
                        }

                        if cursor.goto_first_child() {
                            self.walk_rust_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&impl_name),
                                caller_fn,
                                Some(&impl_name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "use_declaration" => {
                    imports.push(self.node_text(&node, source));
                }
                "call_expression" => {
                    if let Some(func_node) = node.child_by_field_name("function") {
                        let raw_callee = self.node_text(&func_node, source);
                        // Attribute the call to the enclosing fn first, then
                        // fall back to class context, then file. This is what
                        // makes code_callers return method-level granularity
                        // ("apply_changes_insert_only" calls "apply_changes")
                        // instead of impl-level ("Store" calls "apply_changes").
                        let caller = caller_fn.or(parent).unwrap_or(file_path).to_string();

                        // Resolve method calls to qualified names for graph matching:
                        // self.method() → ParentType::method (inside impl ParentType)
                        // Self::method() → ParentType::method
                        // Type::method() → Type::method (already qualified)
                        // receiver.method() → method (best-effort)
                        let impl_name = self_ctx.or(parent);
                        let callee = if raw_callee.starts_with("self.") {
                            if let Some(p) = impl_name {
                                let method =
                                    raw_callee.strip_prefix("self.").unwrap_or(&raw_callee);
                                format!("{}::{}", p, method)
                            } else {
                                raw_callee
                            }
                        } else if raw_callee.starts_with("Self::") {
                            if let Some(p) = impl_name {
                                let method =
                                    raw_callee.strip_prefix("Self::").unwrap_or(&raw_callee);
                                format!("{}::{}", p, method)
                            } else {
                                raw_callee
                            }
                        } else if raw_callee.contains("::") {
                            // Path calls: `Type::method` matches qualified
                            // method nodes, but `crate_or_module::free_fn`
                            // (e.g. grep_cli::unescape from another crate in
                            // the workspace) never matches — function nodes
                            // are named bare. Keep the trailing Type::method
                            // pair when the second-to-last segment looks like
                            // a type; otherwise resolve to the last segment.
                            // std/core/alloc stay qualified: they're external
                            // and stripping would only forge false edges to
                            // same-named local functions.
                            let segs: Vec<&str> = raw_callee.split("::").collect();
                            let first = segs[0];
                            if first == "std" || first == "core" || first == "alloc" {
                                raw_callee
                            } else {
                                let n = segs.len();
                                let second_last_is_type = n >= 2
                                    && segs[n - 2].chars().next().is_some_and(|c| c.is_uppercase());
                                if second_last_is_type {
                                    format!("{}::{}", segs[n - 2], segs[n - 1])
                                } else {
                                    segs[n - 1].to_string()
                                }
                            }
                        } else if let Some(dot_pos) = raw_callee.rfind('.') {
                            raw_callee[dot_pos + 1..].to_string() // Strip receiver
                        } else {
                            raw_callee // Free function
                        };

                        calls.push(CallSite::with_args(
                            caller,
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                "macro_invocation" => {
                    // Track macro calls (e.g., format!, vec!, json!, println!)
                    if let Some(name_node) = node.child_by_field_name("macro") {
                        let macro_name = self.node_text(&name_node, source);
                        let caller = caller_fn.or(parent).unwrap_or(file_path).to_string();
                        calls.push(CallSite::with_args(
                            caller,
                            format!("{}!", macro_name),
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                _ => {}
            }

            if cursor.goto_first_child() {
                self.walk_rust_node(
                    cursor, source, file_path, elements, imports, calls, parent, caller_fn,
                    self_ctx,
                );
                cursor.goto_parent();
            }

            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }

    fn extract_go(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_go_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Go,
            elements,
            imports,
            calls,
        })
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    fn walk_go_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            let kind = node.kind();

            match kind {
                "function_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Function,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });

                        // Recurse with this fn as parent so calls inside get
                        // attributed to it. Without this Go calls were ALL
                        // file-attributed because the bottom recursion uses
                        // the unchanged outer parent (None at file scope).
                        if cursor.goto_first_child() {
                            self.walk_go_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "method_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Method,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });

                        // Same as function_declaration — recurse with method
                        // name as parent for correct call attribution.
                        if cursor.goto_first_child() {
                            self.walk_go_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "type_declaration" => {
                    // Handle struct and interface types. Recurse explicitly and
                    // skip the generic recursion at the bottom of the loop so
                    // type_spec is not visited twice.
                    if cursor.goto_first_child() {
                        self.walk_go_node(
                            cursor, source, file_path, elements, imports, calls, parent,
                        );
                        cursor.goto_parent();
                    }
                    if cursor.goto_next_sibling() {
                        continue;
                    }
                    return;
                }
                "type_spec" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);

                        // Determine if struct or interface
                        let elem_kind = if let Some(type_node) = node.child_by_field_name("type") {
                            match type_node.kind() {
                                "struct_type" => ElementKind::Struct,
                                "interface_type" => ElementKind::Interface,
                                _ => ElementKind::Struct,
                            }
                        } else {
                            ElementKind::Struct
                        };

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });

                        // TODO Go embedding: emit EXTENDS edges for embedded struct types.
                        // A field_declaration inside struct_type with only a `type` field
                        // (no `name` field) is an embedded type — the closest analog to
                        // inheritance in Go. Example: `type Dog struct { Animal; name string }`
                        // emits EXTENDS Dog→Animal.
                        if let Some(type_node) = node.child_by_field_name("type")
                            && type_node.kind() == "struct_type"
                            && let Some(field_list) = type_node.child(1)
                        {
                            // field_declaration_list
                            let mut fc = field_list.walk();
                            if fc.goto_first_child() {
                                loop {
                                    let field = fc.node();
                                    if field.kind() == "field_declaration" {
                                        // Embedded: `type` present, `name` absent
                                        if field.child_by_field_name("name").is_none()
                                            && let Some(embedded_type) =
                                                field.child_by_field_name("type")
                                        {
                                            let embedded_name =
                                                self.node_text(&embedded_type, source);
                                            elements.push(CodeElement {
                                                name: format!(
                                                    "{}::extends::{}",
                                                    name, embedded_name
                                                ),
                                                kind: ElementKind::Type,
                                                start_line: field.start_position().row,
                                                end_line: field.end_position().row,
                                                parent: Some(name.clone()),
                                                references: vec![embedded_name],
                                                ..Default::default()
                                            });
                                        }
                                    }
                                    if !fc.goto_next_sibling() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                "import_declaration" => {
                    imports.push(self.node_text(&node, source));
                }
                "call_expression" => {
                    if let Some(func_node) = node.child_by_field_name("function") {
                        let callee = self.node_text(&func_node, source);
                        let caller = parent.unwrap_or(file_path).to_string();
                        calls.push(CallSite::with_args(
                            caller,
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                _ => {}
            }

            if cursor.goto_first_child() {
                self.walk_go_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }

            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }

    fn extract_php(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_php_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Php,
            elements,
            imports,
            calls,
        })
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    fn walk_php_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            let kind = node.kind();

            match kind {
                // PHP class declaration
                "class_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);

                        // Detect Laravel framework roles from class name and base class
                        let framework_role = self.classify_php_class(&node, source, &name);
                        let elem_kind = match &framework_role {
                            Some(FrameworkRole::Controller) => ElementKind::Controller,
                            Some(FrameworkRole::Service) => ElementKind::Service,
                            Some(FrameworkRole::Entity) => ElementKind::Class,
                            Some(FrameworkRole::Middleware) => ElementKind::Class,
                            _ => ElementKind::Class,
                        };

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            start_col: node.start_position().column,
                            end_col: node.end_position().column,
                            parent: parent.map(String::from),
                            framework_role,
                            ..Default::default()
                        });

                        // Walk children with this class as parent
                        if cursor.goto_first_child() {
                            self.walk_php_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                // Interface declaration
                "interface_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Interface,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_php_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                // Trait declaration
                "trait_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Class,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_php_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                // Enum declaration (PHP 8.1+)
                "enum_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Enum,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_php_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                // Method declaration (inside class/trait/interface)
                "method_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let parameters = self.extract_php_parameters(&node, source);
                        let return_type = self.extract_php_return_type(&node, source);
                        let signature = self.build_php_signature(
                            &name,
                            &parameters,
                            return_type.as_deref(),
                            &node,
                            source,
                        );

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Method,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            start_col: node.start_position().column,
                            end_col: node.end_position().column,
                            parent: parent.map(String::from),
                            parameters,
                            return_type,
                            signature: Some(signature),
                            ..Default::default()
                        });

                        // Walk method body for calls
                        if cursor.goto_first_child() {
                            self.walk_php_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                // Standalone function declaration
                "function_definition" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let parameters = self.extract_php_parameters(&node, source);
                        let return_type = self.extract_php_return_type(&node, source);
                        let signature =
                            self.build_signature(&name, &parameters, return_type.as_deref());

                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Function,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            start_col: node.start_position().column,
                            end_col: node.end_position().column,
                            parent: parent.map(String::from),
                            parameters,
                            return_type,
                            signature: Some(signature),
                            ..Default::default()
                        });

                        if cursor.goto_first_child() {
                            self.walk_php_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                // Use/import statements
                "namespace_use_declaration" => {
                    imports.push(self.node_text(&node, source));
                }
                // Namespace declaration
                "namespace_definition" => {
                    let ns_text = self.node_text(&node, source);
                    imports.push(ns_text);
                }
                // Function calls: foo(), $this->bar(), Class::method(), etc.
                "function_call_expression" => {
                    if let Some(func_node) = node.child_by_field_name("function") {
                        let callee = self.node_text(&func_node, source);
                        let caller = parent.unwrap_or(file_path).to_string();
                        calls.push(CallSite::with_args(
                            caller,
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                // Method calls: $obj->method()
                "member_call_expression" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let method_name = self.node_text(&name_node, source);
                        let callee = if let Some(obj_node) = node.child_by_field_name("object") {
                            let obj = self.node_text(&obj_node, source);
                            format!("{}->{}", obj, method_name)
                        } else {
                            method_name
                        };
                        let caller = parent.unwrap_or(file_path).to_string();
                        calls.push(CallSite::with_args(
                            caller,
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                // Static method calls: Class::method()
                "scoped_call_expression" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let method_name = self.node_text(&name_node, source);
                        let callee = if let Some(scope_node) = node.child_by_field_name("scope") {
                            let scope = self.node_text(&scope_node, source);
                            format!("{}::{}", scope, method_name)
                        } else {
                            method_name
                        };
                        let caller = parent.unwrap_or(file_path).to_string();
                        calls.push(CallSite::with_args(
                            caller,
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                // Object creation: new ClassName()
                "object_creation_expression" => {
                    for i in 0..node.child_count() {
                        if let Some(child) = node.child(i as u32)
                            && (child.kind() == "name" || child.kind() == "qualified_name")
                        {
                            let class_name = self.node_text(&child, source);
                            let caller = parent.unwrap_or(file_path).to_string();
                            calls.push(CallSite::with_args(
                                caller,
                                format!("new {}", class_name),
                                node.start_position().row + 1,
                                self.call_args_of(&node, source),
                            ));
                        }
                    }
                }
                _ => {}
            }

            // Continue traversal
            if cursor.goto_first_child() {
                self.walk_php_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }

            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }

    /// Classify a PHP class based on naming conventions and base class (Laravel-aware)
    fn classify_php_class(
        &self,
        node: &tree_sitter::Node,
        source: &str,
        name: &str,
    ) -> Option<FrameworkRole> {
        if name.ends_with("Controller") {
            return Some(FrameworkRole::Controller);
        }
        if name.ends_with("Service") {
            return Some(FrameworkRole::Service);
        }
        if name.ends_with("Repository") {
            return Some(FrameworkRole::Repository);
        }
        if name.ends_with("Middleware") {
            return Some(FrameworkRole::Middleware);
        }

        // Check base class
        if let Some(base_clause) = node.child_by_field_name("base_clause") {
            let base_text = self.node_text(&base_clause, source);
            if base_text.contains("Model") {
                return Some(FrameworkRole::Entity);
            }
            if base_text.contains("Controller") {
                return Some(FrameworkRole::Controller);
            }
        }

        None
    }

    /// Extract parameters from a PHP function/method
    fn extract_php_parameters(&self, node: &tree_sitter::Node, source: &str) -> Vec<Parameter> {
        let mut params = Vec::new();

        if let Some(params_node) = node.child_by_field_name("parameters") {
            for i in 0..params_node.child_count() {
                if let Some(param) = params_node.child(i as u32)
                    && (param.kind() == "simple_parameter"
                        || param.kind() == "variadic_parameter"
                        || param.kind() == "property_promotion_parameter")
                {
                    let name = param
                        .child_by_field_name("name")
                        .map(|n| self.node_text(&n, source))
                        .unwrap_or_else(|| self.node_text(&param, source));

                    let param_type = param
                        .child_by_field_name("type")
                        .map(|n| self.node_text(&n, source));

                    let default_value = param
                        .child_by_field_name("default_value")
                        .map(|n| self.node_text(&n, source));

                    params.push(Parameter {
                        name,
                        param_type,
                        default_value,
                        start_col: param.start_position().column,
                        end_col: param.end_position().column,
                    });
                }
            }
        }
        params
    }

    /// Extract return type from a PHP function/method
    fn extract_php_return_type(&self, node: &tree_sitter::Node, source: &str) -> Option<String> {
        node.child_by_field_name("return_type")
            .map(|n| self.node_text(&n, source))
    }

    /// Build PHP method signature with visibility
    fn build_php_signature(
        &self,
        name: &str,
        params: &[Parameter],
        return_type: Option<&str>,
        node: &tree_sitter::Node,
        source: &str,
    ) -> String {
        let mut visibility = "";
        let mut is_static = false;
        for i in 0..node.child_count() {
            if let Some(child) = node.child(i as u32) {
                match child.kind() {
                    "visibility_modifier" => {
                        visibility = match self.node_text(&child, source).as_str() {
                            "public" => "public",
                            "protected" => "protected",
                            "private" => "private",
                            _ => "",
                        }
                    }
                    "static_modifier" => is_static = true,
                    _ => {}
                }
            }
        }

        let params_str = params
            .iter()
            .map(|p| {
                let mut s = String::new();
                if let Some(t) = &p.param_type {
                    s.push_str(t);
                    s.push(' ');
                }
                s.push_str(&p.name);
                if let Some(d) = &p.default_value {
                    s.push_str(" = ");
                    s.push_str(d);
                }
                s
            })
            .collect::<Vec<_>>()
            .join(", ");

        let mut sig = String::new();
        if !visibility.is_empty() {
            sig.push_str(visibility);
            sig.push(' ');
        }
        if is_static {
            sig.push_str("static ");
        }
        sig.push_str(&format!("{}({})", name, params_str));
        if let Some(ret) = return_type {
            sig.push_str(&format!(": {}", ret));
        }
        sig
    }

    fn extract_csharp(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_csharp_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::CSharp,
            elements,
            imports,
            calls,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_csharp_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            let kind = node.kind();

            match kind {
                "class_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let framework_role = self.classify_csharp_class(&node, source, &name);
                        let elem_kind = match &framework_role {
                            Some(FrameworkRole::Controller) => ElementKind::Controller,
                            Some(FrameworkRole::Service) => ElementKind::Service,
                            _ => ElementKind::Class,
                        };
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            start_col: node.start_position().column,
                            end_col: node.end_position().column,
                            parent: parent.map(String::from),
                            framework_role,
                            ..Default::default()
                        });

                        // C#: base_list → `:` + identifier(s) separated by commas.
                        // Convention: first identifier is the superclass (EXTENDS),
                        // remaining identifiers starting with `I` or all subsequent are
                        // treated as interfaces (IMPLEMENTS).
                        // We use the simpler heuristic: first non-interface → EXTENDS,
                        // names starting with `I` followed by uppercase → IMPLEMENTS.
                        // To keep it predictable: first entry → EXTENDS, rest → IMPLEMENTS.
                        for i in 0..node.child_count() {
                            if let Some(child) = node.child(i as u32)
                                && child.kind() == "base_list"
                            {
                                self.extract_csharp_base_list(&child, source, &name, elements);
                            }
                        }

                        if cursor.goto_first_child() {
                            self.walk_csharp_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "interface_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Interface,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_csharp_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "struct_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Struct,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_csharp_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "enum_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Enum,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_csharp_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "record_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Class,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_csharp_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "method_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let parameters = self.extract_csharp_parameters(&node, source);
                        let return_type = self.extract_csharp_return_type(&node, source);
                        let signature = self.build_csharp_signature(
                            &name,
                            &parameters,
                            return_type.as_deref(),
                            &node,
                            source,
                        );
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Method,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            start_col: node.start_position().column,
                            end_col: node.end_position().column,
                            parent: parent.map(String::from),
                            parameters,
                            return_type,
                            signature: Some(signature),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_csharp_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "constructor_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let parameters = self.extract_csharp_parameters(&node, source);
                        let signature =
                            self.build_csharp_signature(&name, &parameters, None, &node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Method,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            parameters,
                            signature: Some(signature),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_csharp_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "namespace_declaration" | "file_scoped_namespace_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        imports.push(format!("namespace {}", self.node_text(&name_node, source)));
                    }
                    if cursor.goto_first_child() {
                        self.walk_csharp_node(
                            cursor, source, file_path, elements, imports, calls, parent,
                        );
                        cursor.goto_parent();
                    }
                    if cursor.goto_next_sibling() {
                        continue;
                    }
                    return;
                }
                "using_directive" => {
                    imports.push(self.node_text(&node, source));
                }
                "invocation_expression" => {
                    if let Some(func_node) = node.child_by_field_name("function") {
                        let callee = if func_node.kind() == "member_access_expression" {
                            if let Some(name_node) = func_node.child_by_field_name("name") {
                                let method = self.node_text(&name_node, source);
                                if let Some(expr_node) = func_node.child_by_field_name("expression")
                                {
                                    format!("{}.{}", self.node_text(&expr_node, source), method)
                                } else {
                                    method
                                }
                            } else {
                                self.node_text(&func_node, source)
                            }
                        } else {
                            self.node_text(&func_node, source)
                        };
                        calls.push(CallSite::with_args(
                            parent.unwrap_or(file_path).to_string(),
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                "object_creation_expression" => {
                    if let Some(type_node) = node.child_by_field_name("type") {
                        let class_name = self.node_text(&type_node, source);
                        calls.push(CallSite::with_args(
                            parent.unwrap_or(file_path).to_string(),
                            format!("new {}", class_name),
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                _ => {}
            }

            if cursor.goto_first_child() {
                self.walk_csharp_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }

            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }

    /// Walk a C# `base_list` node and push synthetic EXTENDS / IMPLEMENTS markers.
    ///
    /// The `base_list` node looks like: `: Animal, IRunnable, ISwimmer`
    /// Children: `:` + identifier + `,` + identifier + ...
    ///
    /// Heuristic: the first class-like identifier → EXTENDS; all remaining
    /// identifiers that look like interfaces (start with `I` + uppercase, or
    /// any name after the first) → IMPLEMENTS.
    fn extract_csharp_base_list(
        &self,
        base_list: &tree_sitter::Node,
        source: &str,
        class_name: &str,
        elements: &mut Vec<CodeElement>,
    ) {
        let mut first = true;
        let mut bc = base_list.walk();
        if !bc.goto_first_child() {
            return;
        }
        loop {
            let child = bc.node();
            if child.kind() == "identifier"
                || child.kind() == "type_identifier"
                || child.kind() == "qualified_name"
                || child.kind() == "generic_name"
            {
                let base_name = self.node_text(&child, source);
                // Skip the colon itself (it gets picked up as identifier in some grammars)
                if base_name == ":" {
                    if !bc.goto_next_sibling() {
                        break;
                    }
                    continue;
                }

                if first {
                    // First entry: emit EXTENDS (even if it looks like an interface —
                    // C# allows only one superclass, so the first non-interface is it).
                    elements.push(CodeElement {
                        name: format!("{}::extends::{}", class_name, base_name),
                        kind: ElementKind::Type,
                        start_line: base_list.start_position().row,
                        end_line: base_list.end_position().row,
                        parent: Some(class_name.to_string()),
                        references: vec![base_name],
                        ..Default::default()
                    });
                    first = false;
                } else {
                    // Subsequent entries: emit IMPLEMENTS
                    elements.push(CodeElement {
                        name: format!("{}::implements::{}", class_name, base_name),
                        kind: ElementKind::Type,
                        start_line: base_list.start_position().row,
                        end_line: base_list.end_position().row,
                        parent: Some(class_name.to_string()),
                        references: vec![base_name],
                        ..Default::default()
                    });
                }
            }
            if !bc.goto_next_sibling() {
                break;
            }
        }
    }

    fn classify_csharp_class(
        &self,
        node: &tree_sitter::Node,
        source: &str,
        name: &str,
    ) -> Option<FrameworkRole> {
        if name.ends_with("Controller") {
            return Some(FrameworkRole::Controller);
        }
        if name.ends_with("Service") {
            return Some(FrameworkRole::Service);
        }
        if name.ends_with("Repository") {
            return Some(FrameworkRole::Repository);
        }
        if name.ends_with("Middleware") {
            return Some(FrameworkRole::Middleware);
        }

        if let Some(bases) = node.child_by_field_name("bases") {
            let bases_text = self.node_text(&bases, source);
            if bases_text.contains("ControllerBase") || bases_text.contains("Controller") {
                return Some(FrameworkRole::Controller);
            }
            if bases_text.contains("BackgroundService") {
                return Some(FrameworkRole::Service);
            }
        }

        None
    }

    fn extract_csharp_parameters(&self, node: &tree_sitter::Node, source: &str) -> Vec<Parameter> {
        let mut params = Vec::new();
        if let Some(params_node) = node.child_by_field_name("parameters") {
            for i in 0..params_node.child_count() {
                if let Some(param) = params_node.child(i as u32)
                    && param.kind() == "parameter"
                {
                    let name = param
                        .child_by_field_name("name")
                        .map(|n| self.node_text(&n, source))
                        .unwrap_or_else(|| self.node_text(&param, source));
                    let param_type = param
                        .child_by_field_name("type")
                        .map(|n| self.node_text(&n, source));
                    let default_value = param
                        .child_by_field_name("default")
                        .map(|n| self.node_text(&n, source));
                    params.push(Parameter {
                        name,
                        param_type,
                        default_value,
                        start_col: param.start_position().column,
                        end_col: param.end_position().column,
                    });
                }
            }
        }
        params
    }

    fn extract_csharp_return_type(&self, node: &tree_sitter::Node, source: &str) -> Option<String> {
        node.child_by_field_name("returns")
            .map(|n| self.node_text(&n, source))
    }

    fn build_csharp_signature(
        &self,
        name: &str,
        params: &[Parameter],
        return_type: Option<&str>,
        node: &tree_sitter::Node,
        source: &str,
    ) -> String {
        let mut modifiers: Vec<String> = Vec::new();
        for i in 0..node.child_count() {
            if let Some(child) = node.child(i as u32)
                && child.kind() == "modifier"
            {
                modifiers.push(self.node_text(&child, source));
            }
        }

        let params_str = params
            .iter()
            .map(|p| {
                let mut s = String::new();
                if let Some(t) = &p.param_type {
                    s.push_str(t);
                    s.push(' ');
                }
                s.push_str(&p.name);
                if let Some(d) = &p.default_value {
                    s.push_str(" = ");
                    s.push_str(d);
                }
                s
            })
            .collect::<Vec<_>>()
            .join(", ");

        let mut sig = String::new();
        if !modifiers.is_empty() {
            sig.push_str(&modifiers.join(" "));
            sig.push(' ');
        }
        if let Some(ret) = return_type {
            sig.push_str(ret);
            sig.push(' ');
        }
        sig.push_str(&format!("{}({})", name, params_str));
        sig
    }

    fn extract_java(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_java_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Java,
            elements,
            imports,
            calls,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_java_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            let kind = node.kind();

            match kind {
                "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let elem_kind = match kind {
                            "interface_declaration" => ElementKind::Interface,
                            "enum_declaration" => ElementKind::Enum,
                            _ => {
                                let framework_role = self.classify_java_class(&name);
                                match framework_role {
                                    Some(FrameworkRole::Controller) => ElementKind::Controller,
                                    Some(FrameworkRole::Service) => ElementKind::Service,
                                    Some(FrameworkRole::Repository) => ElementKind::Repository,
                                    _ => ElementKind::Class,
                                }
                            }
                        };
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });

                        // Java: `superclass` field → superclass node → type_identifier
                        if let Some(sc_node) = node.child_by_field_name("superclass") {
                            let mut sc_c = sc_node.walk();
                            if sc_c.goto_first_child() {
                                loop {
                                    let n = sc_c.node();
                                    if n.kind() == "type_identifier" {
                                        let super_name = self.node_text(&n, source);
                                        elements.push(CodeElement {
                                            name: format!("{}::extends::{}", name, super_name),
                                            kind: ElementKind::Type,
                                            start_line: node.start_position().row,
                                            end_line: node.end_position().row,
                                            parent: Some(name.clone()),
                                            references: vec![super_name],
                                            ..Default::default()
                                        });
                                        break;
                                    }
                                    if !sc_c.goto_next_sibling() {
                                        break;
                                    }
                                }
                            }
                        }

                        // Java: `interfaces` field → super_interfaces → type_list → type_identifier(s)
                        if let Some(ifaces_node) = node.child_by_field_name("interfaces") {
                            let mut ic = ifaces_node.walk();
                            if ic.goto_first_child() {
                                loop {
                                    let n = ic.node();
                                    if n.kind() == "type_list" {
                                        let mut tc = n.walk();
                                        if tc.goto_first_child() {
                                            loop {
                                                let ti = tc.node();
                                                if ti.kind() == "type_identifier" {
                                                    let iface_name = self.node_text(&ti, source);
                                                    elements.push(CodeElement {
                                                        name: format!(
                                                            "{}::implements::{}",
                                                            name, iface_name
                                                        ),
                                                        kind: ElementKind::Type,
                                                        start_line: node.start_position().row,
                                                        end_line: node.end_position().row,
                                                        parent: Some(name.clone()),
                                                        references: vec![iface_name],
                                                        ..Default::default()
                                                    });
                                                }
                                                if !tc.goto_next_sibling() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    if !ic.goto_next_sibling() {
                                        break;
                                    }
                                }
                            }
                        }

                        if cursor.goto_first_child() {
                            self.walk_java_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "method_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let return_type = node
                            .child_by_field_name("type")
                            .map(|n| self.node_text(&n, source));
                        let parameters = self.extract_java_parameters(&node, source);
                        let signature =
                            self.build_signature(&name, &parameters, return_type.as_deref());
                        let elem_kind = if parent.is_some() {
                            ElementKind::Method
                        } else {
                            ElementKind::Function
                        };
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            return_type,
                            parameters,
                            signature: Some(signature),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_java_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "constructor_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let parameters = self.extract_java_parameters(&node, source);
                        let signature = self.build_signature(&name, &parameters, None);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Method,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            parameters,
                            signature: Some(signature),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_java_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "import_declaration" | "package_declaration" => {
                    imports.push(self.node_text(&node, source));
                }
                "method_invocation" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let method = self.node_text(&name_node, source);
                        let callee = if let Some(obj_node) = node.child_by_field_name("object") {
                            format!("{}.{}", self.node_text(&obj_node, source), method)
                        } else {
                            method
                        };
                        calls.push(CallSite::with_args(
                            parent.unwrap_or(file_path).to_string(),
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                "object_creation_expression" => {
                    if let Some(type_node) = node.child_by_field_name("type") {
                        let class_name = self.node_text(&type_node, source);
                        calls.push(CallSite::with_args(
                            parent.unwrap_or(file_path).to_string(),
                            format!("new {}", class_name),
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                _ => {}
            }

            if cursor.goto_first_child() {
                self.walk_java_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }

            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }

    fn classify_java_class(&self, name: &str) -> Option<FrameworkRole> {
        if name.ends_with("Controller") {
            return Some(FrameworkRole::Controller);
        }
        if name.ends_with("Service") {
            return Some(FrameworkRole::Service);
        }
        if name.ends_with("Repository") {
            return Some(FrameworkRole::Repository);
        }
        None
    }

    fn extract_java_parameters(&self, node: &tree_sitter::Node, source: &str) -> Vec<Parameter> {
        let mut params = Vec::new();
        if let Some(params_node) = node.child_by_field_name("parameters") {
            for i in 0..params_node.child_count() {
                if let Some(param) = params_node.child(i as u32)
                    && param.kind() == "formal_parameter"
                {
                    let name = param
                        .child_by_field_name("name")
                        .map(|n| self.node_text(&n, source))
                        .unwrap_or_else(|| self.node_text(&param, source));
                    let param_type = param
                        .child_by_field_name("type")
                        .map(|n| self.node_text(&n, source));
                    params.push(Parameter {
                        name,
                        param_type,
                        default_value: None,
                        start_col: param.start_position().column,
                        end_col: param.end_position().column,
                    });
                }
            }
        }
        params
    }

    fn extract_c(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_c_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
            false,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::C,
            elements,
            imports,
            calls,
        })
    }

    fn extract_cpp(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_c_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
            true,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Cpp,
            elements,
            imports,
            calls,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_c_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        initial_parent: Option<&str>,
        is_cpp: bool,
    ) {
        // Iterative DFS to avoid stack overflow on large C files (e.g. PostgreSQL
        // tablecmds.c at ~24 K lines produces ASTs deep enough to SIGABRT a thread).
        // parent_stack[d] = parent name for nodes encountered at cursor depth d.
        let mut parent_stack: Vec<Option<String>> = vec![initial_parent.map(String::from)];

        'outer: loop {
            let node = cursor.node();
            let kind = node.kind();
            let current_parent: Option<&str> = parent_stack.last().unwrap().as_deref();

            // child_parent: what "parent" value children of this node should see.
            // Defaults to current_parent; updated for named scopes.
            let mut child_parent: Option<String> = current_parent.map(String::from);

            match kind {
                "function_definition" => {
                    if let Some(fn_name) = self.extract_c_function_name(&node, source) {
                        let parameters = self.extract_c_parameters(&node, source);
                        elements.push(CodeElement {
                            name: fn_name.clone(),
                            kind: if current_parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            },
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: current_parent.map(String::from),
                            parameters,
                            ..Default::default()
                        });
                        child_parent = Some(fn_name);
                    }
                }
                "struct_specifier" | "enum_specifier" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let elem_kind = if kind == "enum_specifier" {
                            ElementKind::Enum
                        } else {
                            ElementKind::Struct
                        };
                        elements.push(CodeElement {
                            name,
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: current_parent.map(String::from),
                            ..Default::default()
                        });
                        // child_parent stays as current_parent — struct members aren't
                        // tracked as methods in C.
                    }
                }
                "preproc_include" => {
                    imports.push(self.node_text(&node, source));
                }
                "call_expression" => {
                    if let Some(func_node) = node.child_by_field_name("function") {
                        let callee = self.node_text(&func_node, source);
                        calls.push(CallSite::with_args(
                            current_parent.unwrap_or(file_path).to_string(),
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                "class_specifier" if is_cpp => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Class,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: current_parent.map(String::from),
                            ..Default::default()
                        });
                        child_parent = Some(name);
                    }
                }
                "namespace_definition" if is_cpp => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        child_parent = Some(name);
                    }
                }
                _ => {}
            }

            // Descend into children using the computed child_parent.
            if cursor.goto_first_child() {
                parent_stack.push(child_parent);
                continue 'outer;
            }

            // No children — walk up until we find a next sibling to visit.
            loop {
                if cursor.goto_next_sibling() {
                    break; // same depth, parent_stack unchanged
                }
                if cursor.goto_parent() {
                    parent_stack.pop();
                    if parent_stack.is_empty() {
                        return;
                    }
                } else {
                    return;
                }
            }
        }
    }

    fn extract_c_function_name(&self, node: &tree_sitter::Node, source: &str) -> Option<String> {
        let declarator = node.child_by_field_name("declarator")?;
        self.unwrap_c_declarator_name(&declarator, source)
    }

    fn unwrap_c_declarator_name(&self, node: &tree_sitter::Node, source: &str) -> Option<String> {
        match node.kind() {
            "function_declarator" => {
                let inner = node.child_by_field_name("declarator")?;
                self.unwrap_c_declarator_name(&inner, source)
            }
            "pointer_declarator" => {
                let inner = node.child_by_field_name("declarator")?;
                self.unwrap_c_declarator_name(&inner, source)
            }
            "identifier" => Some(self.node_text(node, source)),
            _ => {
                // field_identifier and other identifiers
                if node.kind().contains("identifier") {
                    Some(self.node_text(node, source))
                } else {
                    None
                }
            }
        }
    }

    fn extract_c_parameters(&self, node: &tree_sitter::Node, source: &str) -> Vec<Parameter> {
        let mut params = Vec::new();
        let declarator = match node.child_by_field_name("declarator") {
            Some(d) => d,
            None => return params,
        };
        let params_node = match self.find_c_parameter_list(&declarator) {
            Some(p) => p,
            None => return params,
        };
        for i in 0..params_node.child_count() {
            if let Some(param) = params_node.child(i as u32)
                && param.kind() == "parameter_declaration"
            {
                let param_type = param
                    .child_by_field_name("type")
                    .map(|n| self.node_text(&n, source));
                let name = param
                    .child_by_field_name("declarator")
                    .map(|n| self.node_text(&n, source))
                    .unwrap_or_default();
                params.push(Parameter {
                    name,
                    param_type,
                    default_value: None,
                    start_col: param.start_position().column,
                    end_col: param.end_position().column,
                });
            }
        }
        params
    }

    fn find_c_parameter_list<'a>(
        &self,
        node: &tree_sitter::Node<'a>,
    ) -> Option<tree_sitter::Node<'a>> {
        match node.kind() {
            "function_declarator" => node.child_by_field_name("parameters"),
            "pointer_declarator" => {
                let inner = node.child_by_field_name("declarator")?;
                self.find_c_parameter_list(&inner)
            }
            _ => None,
        }
    }

    fn extract_ruby(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_ruby_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Ruby,
            elements,
            imports,
            calls,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_ruby_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            let kind = node.kind();

            match kind {
                "class" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Class,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_ruby_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "module" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Class,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_ruby_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "method" | "singleton_method" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let parameters = self.extract_ruby_parameters(&node, source);
                        let elem_kind = if parent.is_some() {
                            ElementKind::Method
                        } else {
                            ElementKind::Function
                        };
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: elem_kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            parameters,
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_ruby_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "call" => {
                    if let Some(method_node) = node.child_by_field_name("method") {
                        let method = self.node_text(&method_node, source);
                        let callee = if let Some(recv_node) = node.child_by_field_name("receiver") {
                            let recv = self.node_text(&recv_node, source);
                            if method == "require" || method == "require_relative" {
                                imports.push(self.node_text(&node, source));
                                if cursor.goto_next_sibling() {
                                    continue;
                                }
                                return;
                            }
                            format!("{}.{}", recv, method)
                        } else {
                            if method == "require" || method == "require_relative" {
                                imports.push(self.node_text(&node, source));
                                if cursor.goto_next_sibling() {
                                    continue;
                                }
                                return;
                            }
                            method
                        };
                        calls.push(CallSite::with_args(
                            parent.unwrap_or(file_path).to_string(),
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                _ => {}
            }

            if cursor.goto_first_child() {
                self.walk_ruby_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }

            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }

    fn extract_ruby_parameters(&self, node: &tree_sitter::Node, source: &str) -> Vec<Parameter> {
        let mut params = Vec::new();
        if let Some(params_node) = node.child_by_field_name("parameters") {
            for i in 0..params_node.child_count() {
                if let Some(param) = params_node.child(i as u32) {
                    let name = match param.kind() {
                        "identifier" => self.node_text(&param, source),
                        "optional_parameter" => param
                            .child_by_field_name("name")
                            .map(|n| self.node_text(&n, source))
                            .unwrap_or_else(|| self.node_text(&param, source)),
                        "splat_parameter" => param
                            .child_by_field_name("name")
                            .map(|n| format!("*{}", self.node_text(&n, source)))
                            .unwrap_or_else(|| "*".to_string()),
                        _ => continue,
                    };
                    params.push(Parameter {
                        name,
                        param_type: None,
                        default_value: None,
                        start_col: param.start_position().column,
                        end_col: param.end_position().column,
                    });
                }
            }
        }
        params
    }

    fn extract_bash(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        let mut cursor = root.walk();

        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        self.walk_bash_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Bash,
            elements,
            imports,
            calls,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_bash_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            let kind = node.kind();

            match kind {
                "function_definition" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Function,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_bash_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "command" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let callee = self.node_text(&name_node, source);
                        calls.push(CallSite::with_args(
                            parent.unwrap_or(file_path).to_string(),
                            callee,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                _ => {}
            }

            if cursor.goto_first_child() {
                self.walk_bash_node(cursor, source, file_path, elements, calls, parent);
                cursor.goto_parent();
            }

            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }

    /// Leftmost `identifier` descendant's text, or `""` if the node has none.
    /// `x` -> "x"; `req.body` -> "req"; `params[k]` -> "params"; `1` -> "".
    fn base_identifier(&self, node: &tree_sitter::Node, source: &str) -> String {
        if node.kind() == "identifier" {
            return self.node_text(node, source);
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            let found = self.base_identifier(&child, source);
            if !found.is_empty() {
                return found;
            }
        }
        String::new()
    }

    /// One entry per positional argument of an arguments container
    /// (`argument_list` for Python, `arguments` for JS/TS): the arg's base
    /// identifier, or `""` for a non-identifier argument. Preserves positional
    /// alignment (named_children skips commas/parens).
    /// Positional argument identifiers for a call node: try the `arguments`
    /// field, else the first named child that is an argument container
    /// (`argument_list` / `arguments`). Empty when the node has neither
    /// (e.g. bash commands, macro token-trees, exotic call syntaxes).
    fn call_args_of(&self, node: &tree_sitter::Node, source: &str) -> Vec<String> {
        if let Some(a) = node.child_by_field_name("arguments") {
            return self.collect_arg_identifiers(&a, source);
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if matches!(child.kind(), "argument_list" | "arguments") {
                return self.collect_arg_identifiers(&child, source);
            }
        }
        Vec::new()
    }

    fn collect_arg_identifiers(&self, args_node: &tree_sitter::Node, source: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cursor = args_node.walk();
        for child in args_node.named_children(&mut cursor) {
            if child.kind() == "keyword_argument" {
                let val = child.child_by_field_name("value");
                out.push(match val {
                    Some(v) => self.base_identifier(&v, source),
                    None => String::new(),
                });
            } else {
                out.push(self.base_identifier(&child, source));
            }
        }
        out
    }

    fn node_text(&self, node: &tree_sitter::Node, source: &str) -> String {
        Self::char_safe_slice(source, node.start_byte(), node.end_byte()).to_string()
    }

    /// Char-boundary-safe `source[start_byte..end_byte]`. tree-sitter byte
    /// offsets are safe for the exact buffer it parsed, but an embedded-language
    /// region re-parsed against the outer file can yield offsets that land
    /// mid-codepoint — including a range wholly inside one multi-byte char.
    ///
    /// Both ends are floored to a char boundary. The earlier version rounded
    /// `start` *up*, which breaks when the whole range sits inside one char:
    /// `start` walks up until it meets `end` still mid-codepoint, and
    /// `source[start..end]` then panics on the non-boundary `start` index even
    /// though the slice is empty (prod: "start byte index N is not a char
    /// boundary; inside '─'"). Flooring `start` guarantees a boundary.
    fn char_safe_slice(source: &str, start_byte: usize, end_byte: usize) -> &str {
        let len = source.len();
        let mut start = start_byte.min(len);
        let mut end = end_byte.min(len).max(start);
        while start > 0 && !source.is_char_boundary(start) {
            start -= 1;
        }
        while end > start && !source.is_char_boundary(end) {
            end -= 1;
        }
        &source[start..end]
    }

    /// Detect Hono/Express/Fastify route declarations: `app.get('/x', h)`.
    /// Returns (method, path, handler-name?) when the call looks like a route
    /// registration, otherwise None. Handler is None for inline arrow/function
    /// expressions — caller resolves those against the file-level node.
    #[allow(clippy::type_complexity)]
    fn detect_js_route_call(
        &self,
        call_node: &tree_sitter::Node,
        source: &str,
        router_recvs: &std::collections::HashSet<String>,
    ) -> Option<(HttpMethod, String, Option<String>)> {
        let func = call_node.child_by_field_name("function")?;
        if func.kind() != "member_expression" {
            return None;
        }
        let obj = func.child_by_field_name("object")?;
        let prop = func.child_by_field_name("property")?;

        let obj_text = self.node_text(&obj, source);
        let prop_text = self.node_text(&prop, source);

        // Receivers we treat as router-like. Match the rightmost identifier
        // segment so `this.app.get(...)`, `apiRouter.get(...)`, etc. all hit.
        let obj_last_raw = obj_text
            .rsplit(['.', ':'])
            .next()
            .unwrap_or(&obj_text)
            .to_string();
        let obj_last = obj_last_raw.to_ascii_lowercase();
        // Match if the receiver matches one of: well-known names, ends in
        // "app"/"router", OR was assigned `new Hono()` / `express()` /
        // `Router()` etc. anywhere in the file (collected pre-walk).
        let is_router_recv = matches!(
            obj_last.as_str(),
            "app" | "router" | "api" | "server" | "fastify" | "hono"
        ) || obj_last.ends_with("app")
            || obj_last.ends_with("router")
            || router_recvs.contains(obj_last_raw.as_str());
        if !is_router_recv {
            return None;
        }

        let method = match prop_text.as_str() {
            "get" => HttpMethod::Get,
            "post" => HttpMethod::Post,
            "put" => HttpMethod::Put,
            "delete" => HttpMethod::Delete,
            "patch" => HttpMethod::Patch,
            "options" => HttpMethod::Options,
            "head" => HttpMethod::Head,
            // `app.all('/x', h)` is verb-agnostic — treat as GET for diagram
            // display since the renderer keys on (method, path) uniqueness.
            "all" => HttpMethod::Get,
            _ => return None,
        };

        let args = call_node.child_by_field_name("arguments")?;
        let mut arg_children: Vec<tree_sitter::Node> = Vec::new();
        let mut ac = args.walk();
        if ac.goto_first_child() {
            loop {
                let n = ac.node();
                // Skip punctuation tokens: `(`, `)`, `,`.
                if n.is_named() {
                    arg_children.push(n);
                }
                if !ac.goto_next_sibling() {
                    break;
                }
            }
        }
        if arg_children.is_empty() {
            return None;
        }

        // First arg = path. Accept string literal or template_string with no
        // interpolation. Anything else (regex, variable) → not a static route.
        let path = self.extract_string_literal(&arg_children[0], source)?;
        if !path.starts_with('/') {
            return None;
        }

        // Last arg = handler. Identifier → use that name. Member expression
        // like `this.handleX` → use the property. Arrow/function expression →
        // None (graph_builder falls back to the file node).
        let handler = arg_children.last().and_then(|h| match h.kind() {
            "identifier" => Some(self.node_text(h, source)),
            "member_expression" => h
                .child_by_field_name("property")
                .map(|p| self.node_text(&p, source)),
            _ => None,
        });

        Some((method, path, handler))
    }

    /// Read a string literal (`"foo"`, `'foo'`, or `` `foo` ``) without
    /// interpolation. Returns None for any other node kind.
    fn extract_string_literal(&self, node: &tree_sitter::Node, source: &str) -> Option<String> {
        match node.kind() {
            "string" => {
                // tree-sitter-typescript wraps the value in `string_fragment`
                // children. Grab the concatenation of all fragments.
                let mut out = String::new();
                let mut cur = node.walk();
                if cur.goto_first_child() {
                    loop {
                        let c = cur.node();
                        if c.kind() == "string_fragment" {
                            out.push_str(&self.node_text(&c, source));
                        }
                        if !cur.goto_next_sibling() {
                            break;
                        }
                    }
                }
                if out.is_empty() {
                    // Fall back to raw text minus surrounding quotes — this
                    // path is taken by tree-sitter-javascript which has no
                    // `string_fragment` node kind.
                    let raw = self.node_text(node, source);
                    let trimmed = raw
                        .trim_start_matches(['"', '\'', '`'])
                        .trim_end_matches(['"', '\'', '`'])
                        .to_string();
                    if trimmed.is_empty() {
                        return None;
                    }
                    return Some(trimmed);
                }
                Some(out)
            }
            "template_string" => {
                // Reject any template_string containing a substitution — those
                // are dynamic routes and we cannot key them statically.
                let mut has_subst = false;
                let mut out = String::new();
                let mut cur = node.walk();
                if cur.goto_first_child() {
                    loop {
                        let c = cur.node();
                        if c.kind() == "template_substitution" {
                            has_subst = true;
                            break;
                        }
                        if c.kind() == "string_fragment" || !c.is_named() {
                            out.push_str(&self.node_text(&c, source));
                        }
                        if !cur.goto_next_sibling() {
                            break;
                        }
                    }
                }
                if has_subst {
                    return None;
                }
                let cleaned = out.trim_matches('`').to_string();
                if cleaned.is_empty() {
                    None
                } else {
                    Some(cleaned)
                }
            }
            _ => None,
        }
    }

    /// Recursively scan a JS/TS expression subtree for `require("x")` /
    /// `import("x")` calls and push the string-literal argument into `imports`.
    /// Used to surface module-level CommonJS imports that the main walker
    /// would otherwise skip (the lexical_declaration arm short-circuits the
    /// generic descent that would normally reach call_expression nodes).
    fn collect_js_require_imports(
        &self,
        node: &tree_sitter::Node,
        source: &str,
        imports: &mut Vec<String>,
    ) {
        if node.kind() == "call_expression"
            && let Some(func) = node.child_by_field_name("function")
        {
            let callee = self.node_text(&func, source);
            if callee == "require" || callee == "import" {
                // Find arguments node — fall back to a positional scan
                // when the field name is missing (varies across grammar
                // versions).
                let args_node = node.child_by_field_name("arguments").or_else(|| {
                    let mut found = None;
                    let mut nc = node.walk();
                    if nc.goto_first_child() {
                        loop {
                            if nc.node().kind() == "arguments" {
                                found = Some(nc.node());
                                break;
                            }
                            if !nc.goto_next_sibling() {
                                break;
                            }
                        }
                    }
                    found
                });
                if let Some(args) = args_node {
                    let mut c = args.walk();
                    if c.goto_first_child() {
                        loop {
                            let n = c.node();
                            if n.is_named() {
                                let raw = self.node_text(&n, source);
                                let trimmed = raw
                                    .trim_start_matches(['"', '\'', '`'])
                                    .trim_end_matches(['"', '\'', '`'])
                                    .to_string();
                                if !trimmed.is_empty() && !trimmed.contains(['{', '}', '$']) {
                                    imports.push(trimmed);
                                }
                                break;
                            }
                            if !c.goto_next_sibling() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        for i in 0..node.child_count() {
            if let Some(child) = node.child(i as u32) {
                self.collect_js_require_imports(&child, source, imports);
            }
        }
    }

    /// Walk a `class_heritage` node from a JS/TS class declaration and push
    /// synthetic EXTENDS / IMPLEMENTS marker elements for the graph builder.
    ///
    /// JS grammar:  class_heritage → `extends` + identifier
    /// TS grammar:  class_heritage → extends_clause (field `value`) +
    ///                               implements_clause (type_identifier children)
    fn extract_js_heritage(
        &self,
        heritage: &tree_sitter::Node,
        source: &str,
        class_name: &str,
        elements: &mut Vec<CodeElement>,
    ) {
        let mut hc = heritage.walk();
        if !hc.goto_first_child() {
            return;
        }
        loop {
            let child = hc.node();
            match child.kind() {
                // TS: extends_clause has a `value` field with the parent class name
                "extends_clause" => {
                    if let Some(val) = child.child_by_field_name("value") {
                        let parent_name = self.node_text(&val, source);
                        elements.push(CodeElement {
                            name: format!("{}::extends::{}", class_name, parent_name),
                            kind: ElementKind::Type,
                            start_line: child.start_position().row,
                            end_line: child.end_position().row,
                            parent: Some(class_name.to_string()),
                            references: vec![parent_name],
                            ..Default::default()
                        });
                    }
                }
                // TS: implements_clause lists type_identifier children
                "implements_clause" => {
                    let mut ic = child.walk();
                    if ic.goto_first_child() {
                        loop {
                            let iface = ic.node();
                            if iface.kind() == "type_identifier" || iface.kind() == "identifier" {
                                let iface_name = self.node_text(&iface, source);
                                elements.push(CodeElement {
                                    name: format!("{}::implements::{}", class_name, iface_name),
                                    kind: ElementKind::Type,
                                    start_line: child.start_position().row,
                                    end_line: child.end_position().row,
                                    parent: Some(class_name.to_string()),
                                    references: vec![iface_name],
                                    ..Default::default()
                                });
                            }
                            if !ic.goto_next_sibling() {
                                break;
                            }
                        }
                    }
                }
                // JS (plain): class_heritage has `extends` keyword + identifier directly
                "identifier" | "type_identifier" => {
                    // In JS the class_heritage node directly holds the parent identifier
                    // (there is no extends_clause wrapper). Check that a preceding sibling
                    // was the `extends` keyword to distinguish from any other identifier.
                    let parent_name = self.node_text(&child, source);
                    elements.push(CodeElement {
                        name: format!("{}::extends::{}", class_name, parent_name),
                        kind: ElementKind::Type,
                        start_line: child.start_position().row,
                        end_line: child.end_position().row,
                        parent: Some(class_name.to_string()),
                        references: vec![parent_name],
                        ..Default::default()
                    });
                }
                _ => {}
            }
            if !hc.goto_next_sibling() {
                break;
            }
        }
    }

    /// Extract decorators from a node (looks at preceding siblings)
    fn extract_decorators(&self, node: &tree_sitter::Node, source: &str) -> Vec<Decorator> {
        let mut decorators = Vec::new();

        // Look at previous siblings for decorator nodes
        let mut cursor = node.walk();
        if let Some(parent) = node.parent() {
            for i in 0..parent.child_count() {
                let child = parent.child(i as u32).unwrap();
                if child.id() == node.id() {
                    break; // Reached the current node
                }
                if child.kind() == "decorator"
                    && let Some(dec) = self.parse_decorator(&child, source)
                {
                    decorators.push(dec);
                }
            }
        }
        cursor.reset(*node);
        decorators
    }

    /// Parse a single decorator node
    fn parse_decorator(&self, node: &tree_sitter::Node, source: &str) -> Option<Decorator> {
        // Decorator structure: @ identifier (arguments)?
        let text = self.node_text(node, source);
        let name = text.trim_start_matches('@');

        // Extract decorator name (before parentheses)
        let (dec_name, args_str) = if let Some(paren_pos) = name.find('(') {
            let n = &name[..paren_pos];
            let args = &name[paren_pos..];
            (n.to_string(), args.to_string())
        } else {
            (name.to_string(), String::new())
        };

        // Parse arguments if present
        let arguments = if !args_str.is_empty() {
            args_str
                .trim_matches(|c| c == '(' || c == ')')
                .split(',')
                .map(|s| s.trim().trim_matches(|c| c == '\'' || c == '"').to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            vec![]
        };

        Some(Decorator {
            name: dec_name,
            arguments,
            start_line: node.start_position().row,
            end_line: node.end_position().row,
        })
    }

    /// Classify element by decorators to determine framework role
    fn classify_by_decorators(&self, decorators: &[Decorator]) -> Option<FrameworkRole> {
        for dec in decorators {
            match dec.name.as_str() {
                "Controller" => return Some(FrameworkRole::Controller),
                "Injectable" | "Service" => return Some(FrameworkRole::Service),
                "Repository" => return Some(FrameworkRole::Repository),
                "Entity" => return Some(FrameworkRole::Entity),
                "Module" => return Some(FrameworkRole::Module),
                "Middleware" | "UseMiddleware" => return Some(FrameworkRole::Middleware),
                "Guard" | "UseGuards" => return Some(FrameworkRole::Guard),
                "Pipe" | "UsePipes" => return Some(FrameworkRole::Pipe),
                "Get" | "Post" | "Put" | "Delete" | "Patch" | "Options" | "Head" => {
                    let method = match dec.name.as_str() {
                        "Get" => HttpMethod::Get,
                        "Post" => HttpMethod::Post,
                        "Put" => HttpMethod::Put,
                        "Delete" => HttpMethod::Delete,
                        "Patch" => HttpMethod::Patch,
                        "Options" => HttpMethod::Options,
                        "Head" => HttpMethod::Head,
                        _ => HttpMethod::Get,
                    };
                    let path = dec.arguments.first().cloned().unwrap_or_default();
                    return Some(FrameworkRole::Route { method, path });
                }
                // Python web frameworks: FastAPI `@app.get('/x')` /
                // `@router.post('/x')`, Flask `@app.route('/x')`. The decorator
                // name is `<obj>.<verb>`; require the `.` receiver so a bare
                // local function named `get` is never mistaken for a route.
                other => {
                    if let Some((_, verb)) = other.rsplit_once('.') {
                        let method = match verb {
                            "get" => Some(HttpMethod::Get),
                            "post" => Some(HttpMethod::Post),
                            "put" => Some(HttpMethod::Put),
                            "delete" => Some(HttpMethod::Delete),
                            "patch" => Some(HttpMethod::Patch),
                            "options" => Some(HttpMethod::Options),
                            "head" => Some(HttpMethod::Head),
                            // Flask `@app.route` — verbs live in `methods=`; the
                            // ROUTE node only needs to mark the handler.
                            "route" => Some(HttpMethod::Get),
                            _ => None,
                        };
                        if let Some(method) = method {
                            let path = dec.arguments.first().cloned().unwrap_or_default();
                            return Some(FrameworkRole::Route { method, path });
                        }
                    }
                }
            }
        }
        None
    }

    /// Extract function parameters from a node
    fn extract_parameters(&self, node: &tree_sitter::Node, source: &str) -> Vec<Parameter> {
        let mut params = Vec::new();

        if let Some(params_node) = node.child_by_field_name("parameters") {
            for i in 0..params_node.child_count() {
                if let Some(param) = params_node.child(i as u32) {
                    let param_kind = param.kind();
                    if param_kind == "formal_parameter"
                        || param_kind == "required_parameter"
                        || param_kind == "optional_parameter"
                        || param_kind == "identifier"
                        || param_kind == "typed_parameter"
                    {
                        let name = param
                            .child_by_field_name("name")
                            .or_else(|| param.child_by_field_name("pattern"))
                            .map(|n| self.node_text(&n, source))
                            .unwrap_or_else(|| self.node_text(&param, source));

                        let param_type = param
                            .child_by_field_name("type")
                            .map(|n| self.node_text(&n, source));

                        let default_value = param
                            .child_by_field_name("value")
                            .map(|n| self.node_text(&n, source));

                        params.push(Parameter {
                            name,
                            param_type,
                            default_value,
                            start_col: param.start_position().column,
                            end_col: param.end_position().column,
                        });
                    }
                }
            }
        }
        params
    }

    /// Extract return type from a function node
    fn extract_return_type(&self, node: &tree_sitter::Node, source: &str) -> Option<String> {
        node.child_by_field_name("return_type")
            .map(|n| self.node_text(&n, source))
    }

    /// Build a function signature string
    fn build_signature(
        &self,
        name: &str,
        params: &[Parameter],
        return_type: Option<&str>,
    ) -> String {
        let params_str = params
            .iter()
            .map(|p| {
                if let Some(t) = &p.param_type {
                    format!("{}: {}", p.name, t)
                } else {
                    p.name.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ");

        if let Some(ret) = return_type {
            format!("{}({}) -> {}", name, params_str, ret)
        } else {
            format!("{}({})", name, params_str)
        }
    }
}

impl Default for CodeParser {
    fn default() -> Self {
        Self::new()
    }
}

/// Convert a possibly-absolute path into a stable project-relative form so
/// the same file never enters the graph twice under both shapes (`./src/x.rs`
/// vs `/abs/.../src/x.rs`). If the path is absolute and falls under
/// `current_dir()`, strip that prefix and prepend `./`. Otherwise pass through.
pub fn normalize_file_path(path: &Path) -> String {
    let raw = path.to_string_lossy().to_string();
    if !path.is_absolute() {
        return raw;
    }
    if let Ok(cwd) = std::env::current_dir()
        && let Ok(rel) = path.strip_prefix(&cwd)
    {
        let s = rel.to_string_lossy();
        if s.starts_with("./") || s.is_empty() {
            return s.into_owned();
        }
        return format!("./{}", s);
    }
    raw
}

/// Collect identifier names assigned to Hono/Express/Fastify instances.
/// Returns the set of receiver names that should be treated as router-like
/// even when the variable name doesn't end in "app"/"router". Pure text scan
/// — running a second tree-sitter pass would dominate the parse cost for the
/// tiny payoff of catching `auth.get(...)` after `const auth = new Hono()`.
fn collect_router_receivers(source: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    // Each pattern marks "everything left of this token, after the assignment,
    // is a router receiver". We then walk back to capture the identifier.
    let needles: &[&str] = &[
        " = new Hono(",
        " = new Hono <", // generic: new Hono<Env>(...)
        " = new Hono<",
        " = Hono(",
        " = express(",
        " = new express(",
        " = new Fastify(",
        " = Fastify(",
        " = fastify(",
        " = new Router(",
        " = Router(",
        " = express.Router(",
        " = Express(",
    ];
    for needle in needles {
        let mut start = 0usize;
        while let Some(idx) = source[start..].find(needle) {
            let abs = start + idx;
            // Walk backwards from `abs` to capture the identifier.
            let prefix = &source[..abs];
            let ident: String = prefix
                .chars()
                .rev()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if !ident.is_empty() {
                out.insert(ident);
            }
            start = abs + needle.len();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    // Regression: tree-sitter offsets from an embedded-language re-parse can
    // land inside a multi-byte char. The old start-rounds-up guard panicked
    // with "start byte index N is not a char boundary; inside '─'" when the
    // whole [start,end) range sat inside one codepoint. char_safe_slice must
    // never panic and must return char-aligned slices.
    #[test]
    fn char_safe_slice_handles_range_inside_one_multibyte_char() {
        // "a─b": 'a'(0) ─=E2 94 80 (bytes 1..4) 'b'(4); len 5. Boundaries: 0,1,4,5.
        let s = "a─b";
        // Range entirely inside the ─ (bytes 2..3) — the exact prod crash shape.
        assert_eq!(CodeParser::char_safe_slice(s, 2, 3), ""); // floors to [1..1]
        assert_eq!(CodeParser::char_safe_slice(s, 3, 3), ""); // [1..1]
        // Partial overlaps still never panic and stay char-aligned.
        assert_eq!(CodeParser::char_safe_slice(s, 0, 2), "a"); // [0..1]
        assert_eq!(CodeParser::char_safe_slice(s, 2, 5), "─b"); // start floors 2->1 => [1..5]
        assert_eq!(CodeParser::char_safe_slice(s, 0, 4), "a─"); // [0..4]
        // Out-of-range offsets clamp, never panic.
        assert_eq!(CodeParser::char_safe_slice(s, 0, 999), "a─b");
        assert_eq!(CodeParser::char_safe_slice(s, 999, 999), "");
        // Exhaustive: no (start,end) pair panics.
        for a in 0..=6 {
            for b in 0..=6 {
                let out = CodeParser::char_safe_slice(s, a, b);
                assert!(s.contains(out) || out.is_empty());
            }
        }
    }

    #[test]
    fn test_parse_python_routes_become_route_nodes() {
        // GANGLIA_TEST_REPORT §5b: FastAPI/Flask handlers must be ROUTE nodes so
        // code_route_trace can follow them, like JS/TS routes.
        let mut parser = CodeParser::new();
        let code = r#"
from fastapi import FastAPI, APIRouter
app = FastAPI()
router = APIRouter()

@app.get("/items/{id}")
async def get_item(id: int):
    return {"id": id}

@router.post("/users")
def create_user(u):
    return u

@app.route("/legacy")
def legacy():
    return "ok"

def not_a_route():
    return 1
"#;
        let result = parser.parse(Path::new("api.py"), code).unwrap();
        assert_eq!(result.language, Language::Python);
        let routes: Vec<&str> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Route)
            .map(|e| e.name.as_str())
            .collect();
        assert!(routes.contains(&"get_item"), "fastapi get: {routes:?}");
        assert!(routes.contains(&"create_user"), "router post: {routes:?}");
        assert!(routes.contains(&"legacy"), "flask route: {routes:?}");
        assert!(
            !routes.contains(&"not_a_route"),
            "plain fn must not be a route"
        );
    }

    #[test]
    fn test_parse_rust_function() {
        let mut parser = CodeParser::new();
        let code = r#"
pub fn hello_world() -> String {
    "hello".to_string()
}
"#;
        let result = parser.parse(Path::new("test.rs"), code).unwrap();
        assert_eq!(result.language, Language::Rust);
        let funcs: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Function)
            .collect();
        assert_eq!(funcs.len(), 1);
        assert_eq!(funcs[0].name, "hello_world");
    }

    #[test]
    fn test_parse_rust_struct_and_impl() {
        let mut parser = CodeParser::new();
        let code = r#"
pub struct MyStruct {
    value: i32,
}

impl MyStruct {
    pub fn new(v: i32) -> Self {
        Self { value: v }
    }

    pub fn get_value(&self) -> i32 {
        self.value
    }
}
"#;
        let result = parser.parse(Path::new("test.rs"), code).unwrap();
        let structs: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Struct)
            .collect();
        assert_eq!(structs.len(), 1);
        assert_eq!(structs[0].name, "MyStruct");

        let methods: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Method)
            .collect();
        assert!(
            methods.len() >= 2,
            "Should have at least 2 methods: {:?}",
            methods.iter().map(|m| &m.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_parse_rust_self_call_resolution() {
        let mut parser = CodeParser::new();
        let code = r#"
impl Server {
    fn handle(&self) {
        self.process();
    }

    fn process(&self) {}
}
"#;
        let result = parser.parse(Path::new("test.rs"), code).unwrap();
        // self.process() inside impl Server should resolve to Server::process
        let calls: Vec<_> = result
            .calls
            .iter()
            .filter(|c| c.callee.contains("process"))
            .collect();
        assert!(!calls.is_empty(), "Should capture self.process() call");
        let callee = &calls[0].callee;
        assert!(
            callee.contains("Server"),
            "self.process() should resolve to Server::process, got: {}",
            callee
        );
    }

    #[test]
    fn test_parse_rust_use_declarations() {
        let mut parser = CodeParser::new();
        let code = r#"
use std::path::Path;
use crate::config::Language;

fn main() {}
"#;
        let result = parser.parse(Path::new("test.rs"), code).unwrap();
        assert!(result.imports.len() >= 2, "Should have at least 2 imports");
    }

    #[test]
    fn test_parse_js_require_imports() {
        let mut parser = CodeParser::new();
        let code = r#"
const fs = require('fs');
const path = require("path");
const dyn = await import('./mod.js');
import x from 'static-mod';
"#;
        let result = parser.parse(Path::new("test.js"), code).unwrap();
        let joined = result.imports.join("|");
        assert!(
            result.imports.iter().any(|s| s == "fs"),
            "expected fs require, got: {:?}",
            result.imports
        );
        assert!(
            result.imports.iter().any(|s| s == "path"),
            "expected path require, got: {:?}",
            result.imports
        );
        assert!(
            joined.contains("static-mod"),
            "expected ESM import_statement captured, got: {:?}",
            result.imports
        );
    }

    #[test]
    fn test_parse_lua_require_imports() {
        let mut parser = CodeParser::new();
        let code = r#"
local m = require("foo.bar")
local n = require 'baz'
"#;
        let result = parser.parse(Path::new("test.lua"), code).unwrap();
        assert!(
            result.imports.iter().any(|s| s == "foo.bar"),
            "expected foo.bar import, got: {:?}",
            result.imports
        );
        assert!(
            result.imports.iter().any(|s| s == "baz"),
            "expected baz import, got: {:?}",
            result.imports
        );
    }

    #[test]
    fn test_parse_zig_at_import() {
        let mut parser = CodeParser::new();
        let code = r#"
const std = @import("std");
const mine = @import("mine.zig");

pub fn main() void {}
"#;
        let result = parser.parse(Path::new("test.zig"), code).unwrap();
        assert!(
            result.imports.iter().any(|s| s == "std"),
            "expected std import, got: {:?}",
            result.imports
        );
        assert!(
            result.imports.iter().any(|s| s == "mine.zig"),
            "expected mine.zig import, got: {:?}",
            result.imports
        );
    }

    #[test]
    fn test_parse_rust_enum() {
        let mut parser = CodeParser::new();
        let code = r#"
pub enum Color {
    Red,
    Green,
    Blue,
}
"#;
        let result = parser.parse(Path::new("test.rs"), code).unwrap();
        let enums: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Enum)
            .collect();
        assert_eq!(enums.len(), 1);
        assert_eq!(enums[0].name, "Color");
    }

    #[test]
    fn test_language_from_extension() {
        assert_eq!(Language::from_extension("rs"), Language::Rust);
        assert_eq!(Language::from_extension("py"), Language::Python);
        assert_eq!(Language::from_extension("js"), Language::JavaScript);
        assert_eq!(Language::from_extension("ts"), Language::TypeScript);
        assert_eq!(Language::from_extension("tsx"), Language::Tsx);
        assert_eq!(Language::from_extension("go"), Language::Go);
        assert_eq!(Language::from_extension("xyz"), Language::Unknown);
    }

    #[test]
    fn test_unsupported_language_returns_error() {
        let mut parser = CodeParser::new();
        let result = parser.parse(Path::new("test.xyz"), "content");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_csharp_class_and_methods() {
        let mut parser = CodeParser::new();
        let code = r#"
using System;

namespace MyApp
{
    public class AccountManager
    {
        public string GetUser(int id)
        {
            return id.ToString();
        }

        public void DeleteUser(int id)
        {
        }
    }
}
"#;
        let result = parser.parse(Path::new("test.cs"), code).unwrap();
        assert_eq!(result.language, Language::CSharp);

        let classes: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Class)
            .collect();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].name, "AccountManager");

        let methods: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Method)
            .collect();
        assert_eq!(methods.len(), 2);
        let method_names: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
        assert!(method_names.contains(&"GetUser"));
        assert!(method_names.contains(&"DeleteUser"));
    }

    #[test]
    fn test_parse_csharp_interface() {
        let mut parser = CodeParser::new();
        let code = r#"
public interface IUserRepository
{
    string FindById(int id);
    void Save(string user);
}
"#;
        let result = parser.parse(Path::new("test.cs"), code).unwrap();
        let interfaces: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Interface)
            .collect();
        assert_eq!(interfaces.len(), 1);
        assert_eq!(interfaces[0].name, "IUserRepository");
    }

    #[test]
    fn test_parse_csharp_struct() {
        let mut parser = CodeParser::new();
        let code = r#"
public struct Point
{
    public int X;
    public int Y;
}
"#;
        let result = parser.parse(Path::new("test.cs"), code).unwrap();
        let structs: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Struct)
            .collect();
        assert_eq!(structs.len(), 1);
        assert_eq!(structs[0].name, "Point");
    }

    #[test]
    fn test_parse_csharp_enum() {
        let mut parser = CodeParser::new();
        let code = r#"
public enum Status
{
    Active,
    Inactive,
    Pending
}
"#;
        let result = parser.parse(Path::new("test.cs"), code).unwrap();
        let enums: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Enum)
            .collect();
        assert_eq!(enums.len(), 1);
        assert_eq!(enums[0].name, "Status");
    }

    #[test]
    fn test_parse_csharp_controller_detection() {
        let mut parser = CodeParser::new();
        let code = r#"
public class UsersController
{
    public string Index() { return "ok"; }
}
"#;
        let result = parser.parse(Path::new("test.cs"), code).unwrap();
        let controllers: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Controller)
            .collect();
        assert_eq!(controllers.len(), 1);
        assert_eq!(controllers[0].name, "UsersController");
    }

    #[test]
    fn test_parse_csharp_imports() {
        let mut parser = CodeParser::new();
        let code = r#"
using System;
using System.Collections.Generic;
using Microsoft.AspNetCore.Mvc;

public class Foo {}
"#;
        let result = parser.parse(Path::new("test.cs"), code).unwrap();
        assert!(
            result.imports.len() >= 3,
            "expected at least 3 using directives, got: {:?}",
            result.imports
        );
    }

    #[test]
    fn test_parse_csharp_method_calls() {
        let mut parser = CodeParser::new();
        let code = r#"
public class OrderService
{
    public void Process()
    {
        var repo = new OrderRepository();
        repo.Save(order);
    }
}
"#;
        let result = parser.parse(Path::new("test.cs"), code).unwrap();
        assert!(!result.calls.is_empty(), "expected calls to be recorded");
    }

    #[test]
    fn test_parse_java_class_and_method() {
        let mut parser = CodeParser::new();
        let code = r#"
package com.example;

import java.util.List;

public class UserService {
    public String findUser(int id) {
        return null;
    }

    public void deleteUser(int id) {
    }
}
"#;
        let result = parser.parse(Path::new("Test.java"), code).unwrap();
        assert_eq!(result.language, Language::Java);

        let classes: Vec<_> = result
            .elements
            .iter()
            .filter(|e| matches!(e.kind, ElementKind::Service))
            .collect();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].name, "UserService");

        let methods: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Method)
            .collect();
        assert_eq!(methods.len(), 2);
        let names: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"findUser"));
        assert!(names.contains(&"deleteUser"));

        assert!(result.imports.len() >= 2);
    }

    #[test]
    fn test_parse_java_interface_and_enum() {
        let mut parser = CodeParser::new();
        let code = r#"
public interface Runnable {
    void run();
}

public enum Status {
    ACTIVE, INACTIVE
}
"#;
        let result = parser.parse(Path::new("Test.java"), code).unwrap();

        let interfaces: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Interface)
            .collect();
        assert_eq!(interfaces.len(), 1);
        assert_eq!(interfaces[0].name, "Runnable");

        let enums: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Enum)
            .collect();
        assert_eq!(enums.len(), 1);
        assert_eq!(enums[0].name, "Status");
    }

    #[test]
    fn test_parse_c_function() {
        let mut parser = CodeParser::new();
        let code = r#"
#include <stdio.h>
#include <stdlib.h>

int add(int a, int b) {
    return a + b;
}

void greet(const char* name) {
    printf("Hello, %s\n", name);
}
"#;
        let result = parser.parse(Path::new("test.c"), code).unwrap();
        assert_eq!(result.language, Language::C);

        let funcs: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Function)
            .collect();
        assert_eq!(funcs.len(), 2);
        let names: Vec<&str> = funcs.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"add"));
        assert!(names.contains(&"greet"));

        assert!(result.imports.len() >= 2);
    }

    #[test]
    fn test_parse_c_struct() {
        let mut parser = CodeParser::new();
        let code = r#"
struct Point {
    int x;
    int y;
};

int get_x(struct Point p) {
    return p.x;
}
"#;
        let result = parser.parse(Path::new("test.c"), code).unwrap();
        let structs: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Struct)
            .collect();
        assert!(
            structs.iter().any(|s| s.name == "Point"),
            "Expected Point struct, got: {:?}",
            structs.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_parse_cpp_class_and_function() {
        let mut parser = CodeParser::new();
        let code = r#"
#include <string>

class Animal {
public:
    void speak() {
        printf("...");
    }
};

int main() {
    return 0;
}
"#;
        let result = parser.parse(Path::new("test.cpp"), code).unwrap();
        assert_eq!(result.language, Language::Cpp);

        let classes: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Class)
            .collect();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].name, "Animal");

        let funcs: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Function)
            .collect();
        assert!(funcs.iter().any(|f| f.name == "main"));
    }

    #[test]
    fn test_parse_ruby_class_and_method() {
        let mut parser = CodeParser::new();
        let code = r#"
class Animal
  def initialize(name)
    @name = name
  end

  def speak
    puts "..."
  end
end
"#;
        let result = parser.parse(Path::new("test.rb"), code).unwrap();
        assert_eq!(result.language, Language::Ruby);

        let classes: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Class)
            .collect();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].name, "Animal");

        let methods: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Method)
            .collect();
        assert!(methods.len() >= 2);
        let names: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"initialize"));
        assert!(names.contains(&"speak"));
    }

    #[test]
    fn test_parse_bash_function() {
        let mut parser = CodeParser::new();
        let code = r#"
#!/bin/bash

greet() {
    echo "Hello, $1"
}

deploy() {
    greet "world"
}
"#;
        let result = parser.parse(Path::new("test.sh"), code).unwrap();
        assert_eq!(result.language, Language::Bash);

        let funcs: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Function)
            .collect();
        assert_eq!(funcs.len(), 2);
        let names: Vec<&str> = funcs.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"greet"));
        assert!(names.contains(&"deploy"));
    }

    // ── EXTENDS / IMPLEMENTS edge tests ──────────────────────────────────────

    #[test]
    fn test_python_single_base_class() {
        let mut parser = CodeParser::new();
        let code = "class Dog(Animal):\n    pass\n";
        let result = parser.parse(Path::new("test.py"), code).unwrap();
        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert_eq!(
            extends.len(),
            1,
            "expected 1 extends marker, got: {:?}",
            extends.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert_eq!(extends[0].name, "Dog::extends::Animal");
        assert_eq!(extends[0].references, vec!["Animal"]);
        assert_eq!(extends[0].parent, Some("Dog".to_string()));
    }

    #[test]
    fn test_python_multiple_base_classes() {
        let mut parser = CodeParser::new();
        let code = "class Dog(Animal, Mixin):\n    pass\n";
        let result = parser.parse(Path::new("test.py"), code).unwrap();
        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert_eq!(
            extends.len(),
            2,
            "expected 2 extends markers, got: {:?}",
            extends.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        let names: Vec<&str> = extends.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"Dog::extends::Animal"),
            "missing Animal: {:?}",
            names
        );
        assert!(
            names.contains(&"Dog::extends::Mixin"),
            "missing Mixin: {:?}",
            names
        );
    }

    #[test]
    fn test_python_no_base_class_no_extends_edge() {
        let mut parser = CodeParser::new();
        let code = "class Plain:\n    pass\n";
        let result = parser.parse(Path::new("test.py"), code).unwrap();
        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert!(
            extends.is_empty(),
            "unexpected extends markers: {:?}",
            extends.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
    }

    // One-shot smoke: walk a real project directory and confirm the parser
    // emits at least one ROUTE element. Skipped by default — set
    // GNG_ROUTE_SMOKE_PATH to a project root to run it.
    #[test]
    fn test_js_route_real_project_smoke() {
        let path = match std::env::var("GNG_ROUTE_SMOKE_PATH") {
            Ok(p) => p,
            Err(_) => return,
        };
        let mut parser = CodeParser::new();
        use crate::graph::{EdgeRelation, GraphBuilder};
        let builder = GraphBuilder::new();
        let mut total_routes = 0usize;
        let mut total_handles = 0usize;
        let mut files = 0usize;
        let mut sample: Vec<String> = Vec::new();
        for entry in walkdir::WalkDir::new(&path)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let s = p.to_string_lossy();
            if s.contains("node_modules")
                || s.contains("/dist/")
                || s.contains("/.git/")
                || s.contains("/target/")
            {
                continue;
            }
            let content = match std::fs::read_to_string(p) {
                Ok(c) => c,
                Err(_) => continue,
            };
            files += 1;
            let result = match parser.parse(p, &content) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let changes = builder.build(&result);
            for n in &changes.nodes {
                if n.kind == "ROUTE" {
                    total_routes += 1;
                    if sample.len() < 8 {
                        sample.push(format!("{} ({})", n.name, n.file_path));
                    }
                }
            }
            for e in &changes.edges {
                if e.relation == EdgeRelation::HandlesRoute {
                    total_handles += 1;
                }
            }
        }
        eprintln!(
            "[smoke] root={} files={} routes={} handles_route={}",
            path, files, total_routes, total_handles
        );
        for line in &sample {
            eprintln!("[smoke]   {}", line);
        }
        assert!(total_routes > 0, "expected ROUTE in {}", path);
        assert!(total_handles > 0, "expected HANDLES_ROUTE in {}", path);
    }

    #[test]
    fn test_js_route_express_app_get() {
        let mut parser = CodeParser::new();
        let code = r#"
const app = express();
app.get('/users/:id', getUser);
app.post('/users', createUser);
"#;
        let result = parser.parse(Path::new("server.js"), code).unwrap();
        let routes: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Route)
            .collect();
        assert_eq!(
            routes.len(),
            2,
            "expected 2 routes, got: {:?}",
            routes.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        let names: std::collections::HashSet<_> = routes.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains("GET /users/:id"));
        assert!(names.contains("POST /users"));
        // Handler captured in references[0].
        let get_route = routes.iter().find(|e| e.name == "GET /users/:id").unwrap();
        assert_eq!(get_route.references, vec!["getUser"]);
    }

    #[test]
    fn test_js_route_hono_named_receiver() {
        // `const auth = new Hono(); auth.get(...)` — receiver isn't named
        // app/router, so we rely on the pre-walk `new Hono()` scan.
        let mut parser = CodeParser::new();
        let code = r#"
const auth = new Hono();
auth.get('/me', getMe);
auth.post('/login', (c) => c.json({}));
"#;
        let result = parser.parse(Path::new("auth.ts"), code).unwrap();
        let routes: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Route)
            .collect();
        assert_eq!(routes.len(), 2);
        let names: std::collections::HashSet<_> = routes.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains("GET /me"));
        assert!(names.contains("POST /login"));
    }

    #[test]
    fn test_js_route_ignores_non_router_call() {
        let mut parser = CodeParser::new();
        let code = r#"
const x = something();
x.get(key);
"#;
        let result = parser.parse(Path::new("misc.ts"), code).unwrap();
        let routes: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Route)
            .collect();
        assert!(routes.is_empty(), "should not detect a route");
    }

    #[test]
    fn test_js_class_extends() {
        let mut parser = CodeParser::new();
        let code = "class Dog extends Animal {\n}\n";
        let result = parser.parse(Path::new("test.js"), code).unwrap();
        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert_eq!(
            extends.len(),
            1,
            "expected 1 extends marker, got: {:?}",
            extends.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert_eq!(extends[0].name, "Dog::extends::Animal");
        assert_eq!(extends[0].references, vec!["Animal"]);
    }

    #[test]
    fn test_ts_class_extends_and_implements() {
        let mut parser = CodeParser::new();
        let code = "class Dog extends Animal implements Runnable, Swimmer {\n}\n";
        let result = parser.parse(Path::new("test.ts"), code).unwrap();

        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert_eq!(
            extends.len(),
            1,
            "expected 1 extends marker: {:?}",
            extends.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert_eq!(extends[0].name, "Dog::extends::Animal");

        let impls: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::implements::"))
            .collect();
        assert_eq!(
            impls.len(),
            2,
            "expected 2 implements markers: {:?}",
            impls.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        let impl_names: Vec<&str> = impls.iter().map(|e| e.name.as_str()).collect();
        assert!(
            impl_names.contains(&"Dog::implements::Runnable"),
            "missing Runnable: {:?}",
            impl_names
        );
        assert!(
            impl_names.contains(&"Dog::implements::Swimmer"),
            "missing Swimmer: {:?}",
            impl_names
        );
    }

    #[test]
    fn test_ts_implements_only() {
        let mut parser = CodeParser::new();
        let code = "class Cat implements Runnable {\n}\n";
        let result = parser.parse(Path::new("test.ts"), code).unwrap();
        let impls: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::implements::"))
            .collect();
        assert_eq!(
            impls.len(),
            1,
            "expected 1 implements marker: {:?}",
            impls.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert_eq!(impls[0].name, "Cat::implements::Runnable");
    }

    #[test]
    fn test_java_extends_and_implements() {
        let mut parser = CodeParser::new();
        let code = "class Dog extends Animal implements Runnable, Swimmer {\n}\n";
        let result = parser.parse(Path::new("test.java"), code).unwrap();

        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert_eq!(
            extends.len(),
            1,
            "expected 1 extends marker: {:?}",
            extends.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert_eq!(extends[0].name, "Dog::extends::Animal");

        let impls: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::implements::"))
            .collect();
        assert_eq!(
            impls.len(),
            2,
            "expected 2 implements markers: {:?}",
            impls.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        let impl_names: Vec<&str> = impls.iter().map(|e| e.name.as_str()).collect();
        assert!(
            impl_names.contains(&"Dog::implements::Runnable"),
            "missing Runnable: {:?}",
            impl_names
        );
        assert!(
            impl_names.contains(&"Dog::implements::Swimmer"),
            "missing Swimmer: {:?}",
            impl_names
        );
    }

    #[test]
    fn test_java_extends_only() {
        let mut parser = CodeParser::new();
        let code = "class Dog extends Animal {\n}\n";
        let result = parser.parse(Path::new("test.java"), code).unwrap();
        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert_eq!(extends.len(), 1);
        assert_eq!(extends[0].name, "Dog::extends::Animal");
        assert!(
            result
                .elements
                .iter()
                .all(|e| !e.name.contains("::implements::"))
        );
    }

    #[test]
    fn test_java_implements_only() {
        let mut parser = CodeParser::new();
        let code = "class Cat implements Runnable {\n}\n";
        let result = parser.parse(Path::new("test.java"), code).unwrap();
        let impls: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::implements::"))
            .collect();
        assert_eq!(impls.len(), 1);
        assert_eq!(impls[0].name, "Cat::implements::Runnable");
        assert!(
            result
                .elements
                .iter()
                .all(|e| !e.name.contains("::extends::"))
        );
    }

    #[test]
    fn test_csharp_extends_and_implements() {
        let mut parser = CodeParser::new();
        let code = "class Dog : Animal, IRunnable, ISwimmer {\n}\n";
        let result = parser.parse(Path::new("test.cs"), code).unwrap();

        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert_eq!(
            extends.len(),
            1,
            "expected 1 extends marker: {:?}",
            extends.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert_eq!(extends[0].name, "Dog::extends::Animal");

        let impls: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::implements::"))
            .collect();
        assert_eq!(
            impls.len(),
            2,
            "expected 2 implements markers: {:?}",
            impls.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        let impl_names: Vec<&str> = impls.iter().map(|e| e.name.as_str()).collect();
        assert!(
            impl_names.contains(&"Dog::implements::IRunnable"),
            "missing IRunnable: {:?}",
            impl_names
        );
        assert!(
            impl_names.contains(&"Dog::implements::ISwimmer"),
            "missing ISwimmer: {:?}",
            impl_names
        );
    }

    #[test]
    fn test_csharp_single_base() {
        let mut parser = CodeParser::new();
        let code = "class Dog : Animal {\n}\n";
        let result = parser.parse(Path::new("test.cs"), code).unwrap();
        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert_eq!(extends.len(), 1);
        assert_eq!(extends[0].name, "Dog::extends::Animal");
        assert!(
            result
                .elements
                .iter()
                .all(|e| !e.name.contains("::implements::"))
        );
    }

    #[test]
    fn test_go_struct_embedding() {
        let mut parser = CodeParser::new();
        let code = "type Dog struct {\n    Animal\n    name string\n}\n";
        let result = parser.parse(Path::new("test.go"), code).unwrap();
        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert_eq!(
            extends.len(),
            1,
            "expected 1 extends marker for embedded type: {:?}",
            extends.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        assert_eq!(extends[0].name, "Dog::extends::Animal");
        assert_eq!(extends[0].references, vec!["Animal"]);
    }

    #[test]
    fn test_go_struct_no_embedding_no_edge() {
        let mut parser = CodeParser::new();
        let code = "type Dog struct {\n    name string\n    age int\n}\n";
        let result = parser.parse(Path::new("test.go"), code).unwrap();
        let extends: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.name.contains("::extends::"))
            .collect();
        assert!(
            extends.is_empty(),
            "unexpected extends markers: {:?}",
            extends.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
    }

    // ── JS walker double-process regression (lexical_declaration fallthrough) ──

    #[test]
    fn test_js_arrow_function_call_not_duplicated() {
        // Before the fix, the lexical_declaration arm would walk the arrow
        // function body once with val_cursor (correct, attributed to "handler"),
        // then fall through to the generic loop-bottom cursor.goto_first_child()
        // which re-walked the same body a second time — producing a duplicate
        // call edge attributed to the outer file scope instead of "handler".
        let mut parser = CodeParser::new();
        let code = "const handler = () => { doWork(); };\n";
        let result = parser.parse(Path::new("test.js"), code).unwrap();

        // Exactly 1 call edge for doWork — not 2.
        let work_calls: Vec<_> = result
            .calls
            .iter()
            .filter(|c| c.callee.contains("doWork"))
            .collect();
        assert_eq!(
            work_calls.len(),
            1,
            "doWork should be recorded exactly once, got {} times: {:?}",
            work_calls.len(),
            work_calls
        );

        // The call must be attributed to "handler", not the file path.
        assert_eq!(
            work_calls[0].caller, "handler",
            "call should be attributed to 'handler', got '{}'",
            work_calls[0].caller
        );
    }

    #[test]
    fn test_js_call_on_const_initializer_is_captured() {
        // Regression: `const x = await svc.method()` — the call on the RHS of a
        // const/let binding must be recorded. Previously the lexical_declaration
        // arm only walked arrow/function initializers and skipped generic
        // descent, so any call in a non-function initializer was dropped.
        let mut parser = CodeParser::new();
        let code = "async function run() {\n  const tokens = await this.authService.generateAuthTokens(uid);\n  const n = helper(1);\n}\n";
        let result = parser.parse(Path::new("test.ts"), code).unwrap();
        let calls: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        assert!(
            calls.iter().any(|c| c.contains("generateAuthTokens")),
            "awaited member call on const RHS must be captured, got: {:?}",
            calls
        );
        assert!(
            calls.iter().any(|c| c.contains("helper")),
            "bare call on const RHS must be captured, got: {:?}",
            calls
        );
    }

    #[test]
    fn test_js_real_method_typed_const_calls_captured() {
        // Verbatim shape from Hoppscotch auth.service.ts generateAuthTokens:
        // typed const initializer + awaited this.method() on a const RHS.
        let mut parser = CodeParser::new();
        let code = "class S {\n  async generateAuthTokens(userUid: string) {\n    const accessTokenPayload: AccessTokenPayload = {\n      iss: this.configService.get('VITE_BASE_URL'),\n    };\n    const refreshToken = await this.generateRefreshToken(userUid);\n    if (E.isLeft(refreshToken)) return E.left(refreshToken.left);\n    return E.right(<AuthTokens>{ access_token: await this.jwtService.sign(accessTokenPayload, {}) });\n  }\n}\n";
        let result = parser.parse(Path::new("auth.service.ts"), code).unwrap();
        let calls: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        assert!(
            calls.iter().any(|c| c.contains("generateRefreshToken")),
            "this.generateRefreshToken on a const RHS must be captured, got: {:?}",
            calls
        );
        assert!(
            calls.iter().any(|c| c.contains("configService")),
            "this.configService.get inside a typed const object must be captured, got: {:?}",
            calls
        );
    }

    #[test]
    fn test_js_call_on_const_initializer_in_class_method() {
        // Same as above but inside a decorated class method (the NestJS
        // controller shape). Verifies the method_definition body path also
        // walks non-function const initializers.
        let mut parser = CodeParser::new();
        let code = "class AuthController {\n  @Post('x')\n  async cb(@GqlUser() user: AuthUser) {\n    const tokens = await this.authService.generateAuthTokens(user.uid);\n    if (E.isLeft(tokens)) throwHTTPErr(tokens.left);\n    return tokens.right;\n  }\n}\n";
        let result = parser.parse(Path::new("auth.controller.ts"), code).unwrap();
        let calls: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        assert!(
            calls.iter().any(|c| c.contains("generateAuthTokens")),
            "awaited member call on const RHS inside a class method must be captured, got: {:?}",
            calls
        );
    }

    #[test]
    fn test_js_const_function_element_not_duplicated() {
        // Ensure the Function element itself is emitted exactly once.
        let mut parser = CodeParser::new();
        let code = "const greet = (name) => name;\n";
        let result = parser.parse(Path::new("test.js"), code).unwrap();

        let fns: Vec<_> = result
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Function && e.name == "greet")
            .collect();
        assert_eq!(
            fns.len(),
            1,
            "Function element 'greet' should appear exactly once, got {}",
            fns.len()
        );
    }
}

// ── Haskell ──────────────────────────────────────────────────────────────────

impl CodeParser {
    fn extract_haskell(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        let mut cursor = root.walk();
        self.walk_haskell_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Haskell,
            elements,
            imports,
            calls,
        })
    }

    fn walk_haskell_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            match node.kind() {
                "function" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: if parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            },
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_haskell_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "data_type" | "newtype" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name,
                            kind: ElementKind::Type,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                    }
                }
                "class_decl" | "instance_decl" => {
                    // walk interior with same parent — class body contains functions
                }
                "import" => {
                    imports.push(self.node_text(&node, source));
                }
                _ => {}
            }

            if cursor.goto_first_child() {
                self.walk_haskell_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }
            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }
}

// ── Julia ─────────────────────────────────────────────────────────────────────

impl CodeParser {
    fn extract_julia(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        let mut cursor = root.walk();
        self.walk_julia_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Julia,
            elements,
            imports,
            calls,
        })
    }

    fn julia_function_name(&self, node: &tree_sitter::Node, source: &str) -> Option<String> {
        // function_definition → signature → call_expression → first child (identifier)
        // or signature → identifier (0-arg functions)
        for i in 0..node.child_count() {
            let child = node.child(i as u32)?;
            if child.kind() == "signature" {
                for j in 0..child.child_count() {
                    let sig_child = child.child(j as u32)?;
                    match sig_child.kind() {
                        "call_expression" => {
                            // first child of call_expression is the callee identifier
                            if let Some(callee) = sig_child.child(0)
                                && callee.kind() == "identifier"
                            {
                                return Some(self.node_text(&callee, source));
                            }
                        }
                        "identifier" => return Some(self.node_text(&sig_child, source)),
                        _ => {}
                    }
                }
            }
            // short_function_definition — first child is a call_expression
            if child.kind() == "call_expression"
                && let Some(callee) = child.child(0)
                && callee.kind() == "identifier"
            {
                return Some(self.node_text(&callee, source));
            }
        }
        None
    }

    fn julia_type_name(&self, node: &tree_sitter::Node, source: &str) -> Option<String> {
        // struct_definition / abstract_definition → type_head → identifier (first child)
        for i in 0..node.child_count() {
            let child = node.child(i as u32)?;
            if child.kind() == "type_head" {
                for j in 0..child.child_count() {
                    let tc = child.child(j as u32)?;
                    if tc.kind() == "identifier" {
                        return Some(self.node_text(&tc, source));
                    }
                    if tc.kind() == "call_expression"
                        && let Some(id) = tc.child(0)
                    {
                        return Some(self.node_text(&id, source));
                    }
                }
            }
            // abstract_definition first child may be identifier directly
            if child.kind() == "identifier" {
                return Some(self.node_text(&child, source));
            }
        }
        None
    }

    fn walk_julia_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            match node.kind() {
                "function_definition" | "macro_definition" => {
                    if let Some(name) = self.julia_function_name(&node, source) {
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: if parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            },
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_julia_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "struct_definition" | "mutable_struct_definition" | "abstract_definition" => {
                    if let Some(name) = self.julia_type_name(&node, source) {
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Struct,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_julia_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "module_definition" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Class,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_julia_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "import_statement" | "using_statement" => {
                    imports.push(self.node_text(&node, source));
                }
                "call_expression" => {
                    if let Some(callee) = node.child(0)
                        && callee.kind() == "identifier"
                    {
                        let name = self.node_text(&callee, source);
                        calls.push(CallSite::with_args(
                            parent.unwrap_or(file_path).to_string(),
                            name,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
                _ => {}
            }

            if cursor.goto_first_child() {
                self.walk_julia_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }
            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }
}

// ── Elixir ────────────────────────────────────────────────────────────────────

impl CodeParser {
    fn extract_elixir(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();

        let root = tree.root_node();
        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });

        let mut cursor = root.walk();
        self.walk_elixir_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );

        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Elixir,
            elements,
            imports,
            calls,
        })
    }

    fn elixir_first_arg_name(&self, node: &tree_sitter::Node, source: &str) -> Option<String> {
        // call → arguments → first child (the function head call or module alias)
        for i in 0..node.child_count() {
            let child = node.child(i as u32)?;
            if child.kind() == "arguments"
                && let Some(first) = child.child(0)
            {
                match first.kind() {
                    "call" => {
                        if let Some(target) = first.child_by_field_name("target") {
                            return Some(self.node_text(&target, source));
                        }
                    }
                    "alias" => return Some(self.node_text(&first, source)),
                    "identifier" => return Some(self.node_text(&first, source)),
                    _ => {}
                }
            }
        }
        None
    }

    fn walk_elixir_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            if node.kind() == "call"
                && let Some(target_node) = node.child_by_field_name("target")
            {
                let target = self.node_text(&target_node, source);
                match target.as_str() {
                    "def" | "defp" | "defmacro" | "defmacrop" => {
                        if let Some(fn_name) = self.elixir_first_arg_name(&node, source) {
                            elements.push(CodeElement {
                                name: fn_name.clone(),
                                kind: if parent.is_some() {
                                    ElementKind::Method
                                } else {
                                    ElementKind::Function
                                },
                                start_line: node.start_position().row,
                                end_line: node.end_position().row,
                                parent: parent.map(String::from),
                                ..Default::default()
                            });
                            if cursor.goto_first_child() {
                                self.walk_elixir_node(
                                    cursor,
                                    source,
                                    file_path,
                                    elements,
                                    imports,
                                    calls,
                                    Some(&fn_name),
                                );
                                cursor.goto_parent();
                            }
                            if cursor.goto_next_sibling() {
                                continue;
                            }
                            return;
                        }
                    }
                    "defmodule" => {
                        if let Some(mod_name) = self.elixir_first_arg_name(&node, source) {
                            elements.push(CodeElement {
                                name: mod_name.clone(),
                                kind: ElementKind::Class,
                                start_line: node.start_position().row,
                                end_line: node.end_position().row,
                                parent: parent.map(String::from),
                                ..Default::default()
                            });
                            if cursor.goto_first_child() {
                                self.walk_elixir_node(
                                    cursor,
                                    source,
                                    file_path,
                                    elements,
                                    imports,
                                    calls,
                                    Some(&mod_name),
                                );
                                cursor.goto_parent();
                            }
                            if cursor.goto_next_sibling() {
                                continue;
                            }
                            return;
                        }
                    }
                    "defstruct" => {
                        // defstruct is declared inside a module, use module name
                    }
                    "import" | "alias" | "use" | "require" => {
                        imports.push(self.node_text(&node, source));
                    }
                    _ => {
                        calls.push(CallSite::with_args(
                            parent.unwrap_or(file_path).to_string(),
                            target,
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                    }
                }
            }

            if cursor.goto_first_child() {
                self.walk_elixir_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }
            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }
}

// ── Swift ─────────────────────────────────────────────────────────────────────

impl CodeParser {
    fn extract_swift(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();
        let root = tree.root_node();
        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });
        let mut cursor = root.walk();
        self.walk_swift_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );
        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Swift,
            elements,
            imports,
            calls,
        })
    }

    fn walk_swift_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            match node.kind() {
                "class_declaration"
                | "struct_declaration"
                | "protocol_declaration"
                | "extension_declaration"
                | "enum_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let kind = if node.kind() == "struct_declaration" {
                            ElementKind::Struct
                        } else if node.kind() == "enum_declaration" {
                            ElementKind::Enum
                        } else {
                            ElementKind::Class
                        };
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_swift_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "function_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: if parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            },
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_swift_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "import_declaration" => {
                    imports.push(self.node_text(&node, source));
                }
                _ => {}
            }
            if cursor.goto_first_child() {
                self.walk_swift_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }
            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }
}

// ── Lua ───────────────────────────────────────────────────────────────────────

impl CodeParser {
    fn extract_lua(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();
        let root = tree.root_node();
        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });
        let mut cursor = root.walk();
        self.walk_lua_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );
        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Lua,
            elements,
            imports,
            calls,
        })
    }

    fn walk_lua_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            match node.kind() {
                "function_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: if parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            },
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_lua_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "function_call" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let callee = self.node_text(&name_node, source);
                        calls.push(CallSite::with_args(
                            parent.unwrap_or(file_path).to_string(),
                            callee.clone(),
                            node.start_position().row + 1,
                            self.call_args_of(&node, source),
                        ));
                        // Lua module import: `require("foo")` / `require "foo"`.
                        if callee == "require"
                            && let Some(args) = node.child_by_field_name("arguments")
                        {
                            let mut c = args.walk();
                            if c.goto_first_child() {
                                loop {
                                    let n = c.node();
                                    if n.is_named() && n.kind() == "string" {
                                        let raw = self.node_text(&n, source);
                                        let trimmed = raw
                                            .trim_start_matches(['"', '\''])
                                            .trim_end_matches(['"', '\''])
                                            .to_string();
                                        if !trimmed.is_empty() {
                                            imports.push(trimmed);
                                        }
                                        break;
                                    }
                                    if !c.goto_next_sibling() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            if cursor.goto_first_child() {
                self.walk_lua_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }
            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }
}

// ── Dart ──────────────────────────────────────────────────────────────────────

impl CodeParser {
    fn extract_dart(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();
        let root = tree.root_node();
        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });
        let mut cursor = root.walk();
        self.walk_dart_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );
        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Dart,
            elements,
            imports,
            calls,
        })
    }

    fn walk_dart_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            match node.kind() {
                "class_declaration" | "extension_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: ElementKind::Class,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_dart_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "enum_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        elements.push(CodeElement {
                            name: self.node_text(&name_node, source),
                            kind: ElementKind::Enum,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                    }
                }
                "function_declaration" | "method_declaration" => {
                    // name lives inside the signature child
                    if let Some(sig) = node.child_by_field_name("signature")
                        && let Some(name_node) = sig.child_by_field_name("name")
                    {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: if parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            },
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_dart_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "function_signature" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name,
                            kind: if parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            },
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                    }
                }
                "import_or_export" => {
                    imports.push(self.node_text(&node, source));
                }
                _ => {}
            }
            if cursor.goto_first_child() {
                self.walk_dart_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }
            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }
}

// ── Scala ─────────────────────────────────────────────────────────────────────

impl CodeParser {
    fn extract_scala(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();
        let root = tree.root_node();
        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });
        let mut cursor = root.walk();
        self.walk_scala_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );
        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Scala,
            elements,
            imports,
            calls,
        })
    }

    fn walk_scala_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            match node.kind() {
                "class_definition" | "trait_definition" | "object_definition"
                | "enum_definition" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        let kind = if node.kind() == "enum_definition" {
                            ElementKind::Enum
                        } else {
                            ElementKind::Class
                        };
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind,
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_scala_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "function_definition" | "function_declaration" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: if parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            },
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_scala_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "import_declaration" => {
                    imports.push(self.node_text(&node, source));
                }
                _ => {}
            }
            if cursor.goto_first_child() {
                self.walk_scala_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }
            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }
}

// ── Zig ───────────────────────────────────────────────────────────────────────

impl CodeParser {
    fn extract_zig(&self, tree: &Tree, source: &str, file_path: &str) -> Result<ParseResult> {
        let mut elements = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();
        let root = tree.root_node();
        elements.push(CodeElement {
            name: file_path.to_string(),
            kind: ElementKind::File,
            start_line: 0,
            end_line: root.end_position().row,
            parent: None,
            ..Default::default()
        });
        let mut cursor = root.walk();
        self.walk_zig_node(
            &mut cursor,
            source,
            file_path,
            &mut elements,
            &mut imports,
            &mut calls,
            None,
        );
        Ok(ParseResult {
            file_path: file_path.to_string(),
            language: Language::Zig,
            elements,
            imports,
            calls,
        })
    }

    fn walk_zig_node(
        &self,
        cursor: &mut tree_sitter::TreeCursor,
        source: &str,
        file_path: &str,
        elements: &mut Vec<CodeElement>,
        imports: &mut Vec<String>,
        calls: &mut Vec<CallSite>,
        parent: Option<&str>,
    ) {
        loop {
            let node = cursor.node();
            match node.kind() {
                "function_declaration" | "function_signature" => {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        let name = self.node_text(&name_node, source);
                        elements.push(CodeElement {
                            name: name.clone(),
                            kind: if parent.is_some() {
                                ElementKind::Method
                            } else {
                                ElementKind::Function
                            },
                            start_line: node.start_position().row,
                            end_line: node.end_position().row,
                            parent: parent.map(String::from),
                            ..Default::default()
                        });
                        if cursor.goto_first_child() {
                            self.walk_zig_node(
                                cursor,
                                source,
                                file_path,
                                elements,
                                imports,
                                calls,
                                Some(&name),
                            );
                            cursor.goto_parent();
                        }
                        if cursor.goto_next_sibling() {
                            continue;
                        }
                        return;
                    }
                }
                "struct_declaration" | "enum_declaration" | "union_declaration" => {
                    // Zig container declarations are anonymous — name comes from var assignment above
                    // Just descend to find inner functions
                }
                // `@import("std")` is the canonical Zig dependency. tree-sitter-zig
                // surfaces it as a builtin call — match by leading-text rather
                // than node kind because the grammar names have churned across
                // crate versions.
                "builtin_function" | "builtin_call" | "BuiltinCall" | "call_expression" => {
                    let text = self.node_text(&node, source);
                    if text.starts_with("@import")
                        && let Some(start) = text.find('"')
                        && let Some(end) = text[start + 1..].find('"')
                    {
                        let path = &text[start + 1..start + 1 + end];
                        if !path.is_empty() {
                            imports.push(path.to_string());
                        }
                    }
                }
                _ => {}
            }
            if cursor.goto_first_child() {
                self.walk_zig_node(cursor, source, file_path, elements, imports, calls, parent);
                cursor.goto_parent();
            }
            if !cursor.goto_next_sibling() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod real_world_large {
    use super::*;

    fn run(dir: &str, exts: &[&str], label: &str) -> (usize, usize, usize, usize, usize, usize) {
        let mut parser = CodeParser::new();
        let mut total = 0usize;
        let mut errors = Vec::new();
        let mut classes = 0usize;
        let mut methods = 0usize;
        let mut functions = 0usize;

        let files: Vec<_> = walkdir::WalkDir::new(dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let ext = e.path().extension().and_then(|x| x.to_str()).unwrap_or("");
                exts.contains(&ext)
            })
            .collect();

        for entry in &files {
            let p = entry.path();
            let content = std::fs::read_to_string(p).unwrap_or_default();
            match parser.parse(p, &content) {
                Ok(result) => {
                    total += 1;
                    classes += result
                        .elements
                        .iter()
                        .filter(|e| {
                            matches!(
                                e.kind,
                                ElementKind::Class
                                    | ElementKind::Controller
                                    | ElementKind::Service
                                    | ElementKind::Interface
                                    | ElementKind::Struct
                                    | ElementKind::Enum
                            )
                        })
                        .count();
                    methods += result
                        .elements
                        .iter()
                        .filter(|e| e.kind == ElementKind::Method)
                        .count();
                    functions += result
                        .elements
                        .iter()
                        .filter(|e| e.kind == ElementKind::Function)
                        .count();
                }
                Err(e) => errors.push(format!(
                    "{}: {}",
                    p.file_name().unwrap_or_default().to_str().unwrap_or("?"),
                    e
                )),
            }
        }

        println!("\n=== {} ===", label);
        println!("  files:     {}/{}", total, files.len());
        println!("  errors:    {}", errors.len());
        println!("  classes/structs/enums: {}", classes);
        println!("  methods:   {}", methods);
        println!("  functions: {}", functions);
        for e in errors.iter().take(3) {
            println!("  ERR: {}", e);
        }

        (
            files.len(),
            total,
            errors.len(),
            classes,
            methods,
            functions,
        )
    }

    #[test]
    fn test_java_guava() {
        let (total, parsed, errs, classes, methods, _) =
            run("/root/gng_tests/guava", &["java"], "Google Guava (Java)");
        assert_eq!(errs, 0, "parse errors in Guava");
        assert_eq!(total, parsed);
        assert!(classes > 100, "expected many classes");
        assert!(methods > 1000, "expected many methods");
    }

    #[test]
    fn test_c_postgres() {
        let (total, parsed, errs, _, _, funcs) =
            run("/root/gng_tests/postgres/src", &["c"], "PostgreSQL (C)");
        assert_eq!(errs, 0, "parse errors in PostgreSQL");
        assert_eq!(total, parsed);
        assert!(funcs > 5000, "expected many functions");
    }

    #[test]
    fn test_cpp_opencv() {
        let (total, parsed, errs, classes, methods, funcs) =
            run("/root/gng_tests/opencv", &["cpp"], "OpenCV (C++)");
        assert_eq!(errs, 0, "parse errors in OpenCV");
        assert_eq!(total, parsed);
        assert!(
            classes + methods + funcs > 1000,
            "expected substantial symbol count"
        );
    }

    #[test]
    fn test_ruby_rails() {
        let (total, parsed, errs, classes, methods, _) =
            run("/root/gng_tests/rails", &["rb"], "Ruby on Rails");
        assert_eq!(errs, 0, "parse errors in Rails");
        assert_eq!(total, parsed);
        assert!(classes > 200, "expected many classes");
        assert!(methods > 2000, "expected many methods");
    }

    #[test]
    fn test_bash_bash_it() {
        let (total, parsed, errs, _, _, funcs) = run(
            "/root/gng_tests/bash-it",
            &["bash", "sh"],
            "Bash-it framework",
        );
        assert_eq!(errs, 0, "parse errors in bash-it");
        assert_eq!(total, parsed);
        assert!(funcs > 50, "expected many bash functions");
    }

    #[test]
    fn test_haskell_hls() {
        let (total, parsed, errs, _, _, funcs) = run(
            "/root/gng_tests/haskell-ls",
            &["hs"],
            "Haskell Language Server",
        );
        assert_eq!(errs, 0, "parse errors in HLS");
        assert_eq!(total, parsed);
        assert!(funcs > 100, "expected many Haskell functions");
    }

    #[test]
    fn rust_path_calls_resolve_to_linkable_names() {
        let mut p = CodeParser::new();
        let src = r#"
pub fn caller_fn() {
    grep_cli::unescape("x");
    crate::module::helper();
    Store::apply_changes();
    widgets::Button::new();
    std::mem::take(&mut v);
}
"#;
        let res = p.parse(std::path::Path::new("/tmp/t.rs"), src).unwrap();
        let callees: Vec<&str> = res.calls.iter().map(|c| c.callee.as_str()).collect();
        // module/crate path to a free fn → last segment (cross-crate linkable)
        assert!(callees.contains(&"unescape"), "got {:?}", callees);
        assert!(callees.contains(&"helper"), "got {:?}", callees);
        // trailing Type::method pair survives
        assert!(
            callees.contains(&"Store::apply_changes"),
            "got {:?}",
            callees
        );
        assert!(callees.contains(&"Button::new"), "got {:?}", callees);
        // std stays fully qualified — no forged local edges
        assert!(callees.contains(&"std::mem::take"), "got {:?}", callees);
    }

    #[test]
    fn test_julia_lang() {
        let (total, parsed, errs, structs, methods, funcs) =
            run("/root/gng_tests/julia-lang", &["jl"], "Julia stdlib");
        assert_eq!(errs, 0, "parse errors in Julia");
        assert_eq!(total, parsed);
        assert!(
            structs + methods + funcs > 200,
            "expected substantial symbol count"
        );
    }

    #[test]
    fn test_elixir_lang() {
        let (total, parsed, errs, modules, methods, funcs) = run(
            "/root/gng_tests/elixir-lang",
            &["ex", "exs"],
            "Elixir stdlib",
        );
        assert_eq!(errs, 0, "parse errors in Elixir");
        assert_eq!(total, parsed);
        assert!(
            modules + methods + funcs > 200,
            "expected substantial symbol count"
        );
    }

    #[test]
    fn test_swift_swiftformat() {
        let (total, parsed, errs, classes, methods, funcs) = run(
            "/root/gng_tests/swiftformat",
            &["swift"],
            "SwiftFormat (Swift)",
        );
        assert_eq!(errs, 0, "parse errors in SwiftFormat");
        assert_eq!(total, parsed);
        assert!(
            classes + methods + funcs > 200,
            "expected substantial symbol count"
        );
    }

    #[test]
    fn test_lua_luacheck() {
        let (total, parsed, errs, _, _, funcs) =
            run("/root/gng_tests/luacheck", &["lua"], "luacheck (Lua)");
        assert_eq!(errs, 0, "parse errors in luacheck");
        assert_eq!(total, parsed);
        assert!(funcs > 50, "expected many Lua functions");
    }

    #[test]
    fn test_dart_flutter() {
        let (total, parsed, errs, classes, methods, funcs) =
            run("/root/gng_tests/flutter", &["dart"], "Flutter (Dart)");
        assert_eq!(errs, 0, "parse errors in Flutter");
        assert_eq!(total, parsed);
        assert!(
            classes + methods + funcs > 1000,
            "expected substantial symbol count"
        );
    }

    #[test]
    fn test_scala_stdlib() {
        let (total, parsed, errs, classes, methods, funcs) =
            run("/root/gng_tests/scala", &["scala"], "Scala stdlib");
        assert_eq!(errs, 0, "parse errors in Scala");
        assert_eq!(total, parsed);
        assert!(
            classes + methods + funcs > 500,
            "expected substantial symbol count"
        );
    }

    #[test]
    fn test_zig_stdlib() {
        let (total, parsed, errs, _, _, funcs) = run("/root/gng_tests/zig", &["zig"], "Zig stdlib");
        assert_eq!(errs, 0, "parse errors in Zig");
        assert_eq!(total, parsed);
        assert!(funcs > 500, "expected many Zig functions");
    }

    // Re-parse the same large file with one-line edits to compare incremental
    // (cached old tree) vs. cold (no prior tree) parse cost.
    // Run with: cargo test --release bench_incremental_parse -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_incremental_parse() {
        let target = "/root/gng_tests/flutter/packages/flutter/lib/src/widgets/framework.dart";
        let original = match std::fs::read_to_string(target) {
            Ok(s) => s,
            Err(_) => {
                eprintln!("Test file not present: {} — skipping", target);
                return;
            }
        };
        let path = std::path::PathBuf::from(target);
        let iterations = 20;

        // COLD: fresh CodeParser each iteration so the tree cache stays empty.
        let mut cold_total = std::time::Duration::ZERO;
        for i in 0..iterations {
            let mut parser = CodeParser::new();
            let edited = original.replacen("/// ", &format!("/// {} ", i), 1);
            let t = std::time::Instant::now();
            let _ = parser.parse(&path, &edited);
            cold_total += t.elapsed();
        }

        // WARM: same CodeParser across iterations — tree cache hits.
        let mut parser = CodeParser::new();
        let _ = parser.parse(&path, &original); // prime the cache
        let mut warm_total = std::time::Duration::ZERO;
        for i in 0..iterations {
            let edited = original.replacen("/// ", &format!("/// {} ", i), 1);
            let t = std::time::Instant::now();
            let _ = parser.parse(&path, &edited);
            warm_total += t.elapsed();
        }
        let cold_avg = cold_total / iterations as u32;
        let warm_avg = warm_total / iterations as u32;
        eprintln!("file: {} ({} bytes)", target, original.len());
        eprintln!("cold parse: {:?} avg", cold_avg);
        eprintln!("warm parse: {:?} avg", warm_avg);
        eprintln!(
            "speedup:    {:.1}x",
            cold_total.as_secs_f64() / warm_total.as_secs_f64()
        );
    }

    #[test]
    fn node_text_survives_multibyte_content() {
        // Regression for the prod panic: a TS/React file with multi-byte
        // (Arabic) content must not panic node_text when a byte offset lands
        // mid-char. Exercises both a cold parse and a warm reparse (tree
        // cache hit) where an inserted edit shifts offsets past the Arabic.
        let mut parser = CodeParser::new();
        let path = std::path::PathBuf::from("arabic.tsx");
        let src = "import { useState } from \"react\";\n\
                   const TITLE = \"مرحبا بكم في التطبيق العربي\";\n\
                   export function App() {\n\
                     const [msg, setMsg] = useState(\"رسالة عربية طويلة هنا\");\n\
                     return msg;\n\
                   }\n";
        let _ = parser.parse(&path, src);
        let edited = src.replacen("useState", "useState /* تعديل عربي */", 1);
        let _ = parser.parse(&path, &edited);
        // Reaching here without a panic is the assertion.
    }
}

#[cfg(test)]
mod call_arg_tests {
    use super::*;

    fn call_to<'a>(r: &'a ParseResult, callee: &str) -> &'a CallSite {
        r.calls
            .iter()
            .find(|c| c.callee == callee)
            .unwrap_or_else(|| panic!("no call to {callee}, calls={:?}", r.calls))
    }

    #[test]
    fn python_captures_simple_args() {
        let mut parser = CodeParser::new();
        let src = "def h(a, b):\n    f(a, b)\n";
        let r = parser.parse(std::path::Path::new("x.py"), src).unwrap();
        assert_eq!(
            call_to(&r, "f").args,
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn python_attribute_base_and_literal_slot() {
        let mut parser = CodeParser::new();
        let src = "def h(req):\n    g(req.body, 42)\n";
        let r = parser.parse(std::path::Path::new("x.py"), src).unwrap();
        assert_eq!(
            call_to(&r, "g").args,
            vec!["req".to_string(), "".to_string()]
        );
    }

    #[test]
    fn python_no_args_is_empty() {
        let mut parser = CodeParser::new();
        let src = "def h():\n    k()\n";
        let r = parser.parse(std::path::Path::new("x.py"), src).unwrap();
        assert!(call_to(&r, "k").args.is_empty());
    }
}

#[cfg(test)]
mod js_call_arg_tests {
    use super::*;

    fn call_to<'a>(r: &'a ParseResult, callee: &str) -> &'a CallSite {
        r.calls
            .iter()
            .find(|c| c.callee == callee)
            .unwrap_or_else(|| panic!("no call to {callee}, calls={:?}", r.calls))
    }

    #[test]
    fn js_captures_simple_args() {
        let mut parser = CodeParser::new();
        let src = "function h(x, y) {\n  k(x, y);\n}\n";
        let r = parser.parse(std::path::Path::new("x.js"), src).unwrap();
        assert_eq!(
            call_to(&r, "k").args,
            vec!["x".to_string(), "y".to_string()]
        );
    }

    #[test]
    fn js_member_base_and_literal_slot() {
        let mut parser = CodeParser::new();
        let src = "function h(obj) {\n  g(obj.p, 1);\n}\n";
        let r = parser.parse(std::path::Path::new("x.js"), src).unwrap();
        assert_eq!(
            call_to(&r, "g").args,
            vec!["obj".to_string(), "".to_string()]
        );
    }

    #[test]
    fn js_new_expression_captures_args() {
        let mut parser = CodeParser::new();
        let src = "function h(a, b) {\n  new Foo(a, b);\n}\n";
        let r = parser.parse(std::path::Path::new("x.js"), src).unwrap();
        assert_eq!(
            call_to(&r, "Foo").args,
            vec!["a".to_string(), "b".to_string()]
        );
    }
}

#[cfg(test)]
mod multilang_call_arg_tests {
    use super::*;

    fn args_of(r: &ParseResult, callee: &str) -> Vec<String> {
        r.calls
            .iter()
            .find(|c| c.callee.contains(callee))
            .unwrap_or_else(|| panic!("no call matching {callee}, calls={:?}", r.calls))
            .args
            .clone()
    }

    #[test]
    fn rust_call_args() {
        let mut p = CodeParser::new();
        let src = "fn h(a: i32, b: i32) {\n    work(a, b);\n}\n";
        let r = p.parse(std::path::Path::new("x.rs"), src).unwrap();
        assert_eq!(args_of(&r, "work"), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn go_call_args() {
        let mut p = CodeParser::new();
        let src = "func h(a int, b int) {\n    work(a, b)\n}\n";
        let r = p.parse(std::path::Path::new("x.go"), src).unwrap();
        assert_eq!(args_of(&r, "work"), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn java_call_args() {
        let mut p = CodeParser::new();
        let src = "class C {\n  void h(String a, String b) {\n    work(a, b);\n  }\n}\n";
        let r = p.parse(std::path::Path::new("C.java"), src).unwrap();
        assert_eq!(args_of(&r, "work"), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn c_call_args() {
        let mut p = CodeParser::new();
        let src = "int h(int a, int b) {\n    work(a, b);\n}\n";
        let r = p.parse(std::path::Path::new("x.c"), src).unwrap();
        assert_eq!(args_of(&r, "work"), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn ruby_call_args() {
        let mut p = CodeParser::new();
        let src = "def h(a, b)\n  work(a, b)\nend\n";
        let r = p.parse(std::path::Path::new("x.rb"), src).unwrap();
        assert_eq!(args_of(&r, "work"), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn csharp_call_args() {
        let mut p = CodeParser::new();
        let src = "class C {\n  void H(int a, int b) {\n    Work(a, b);\n  }\n}\n";
        let r = p.parse(std::path::Path::new("C.cs"), src).unwrap();
        assert_eq!(args_of(&r, "Work"), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn php_call_args() {
        let mut p = CodeParser::new();
        let src = "<?php\nfunction h($a, $b) {\n    work($a, $b);\n}\n";
        let r = p.parse(std::path::Path::new("x.php"), src).unwrap();
        // PHP variables are `$a` — base identifier is the variable_name inner ident.
        let a = args_of(&r, "work");
        assert_eq!(a.len(), 2, "two positional args, got {a:?}");
    }
}
