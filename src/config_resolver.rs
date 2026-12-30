//! Config / secret resolver.
//!
//! Scans parsed source for environment-variable and config-key reads and
//! attributes each read to the *enclosing* function/method as graph nodes and
//! edges. This lets the graph answer "what env vars / config keys / secrets does
//! this symbol read", which in turn enables reusing a feature together with its
//! apiKey / env wiring.
//!
//! Supported patterns (regex per language, plus a lower-confidence generic pass):
//!   - Rust: `std::env::var("X")`, `env::var("X")`, `env!("X")`, `option_env!("X")`
//!   - JS/TS/Astro: `process.env.X`, `process.env["X"]`, `import.meta.env.X`
//!   - Python: `os.environ["X"]`, `os.environ.get("X")`, `os.getenv("X")`
//!   - Go: `os.Getenv("X")`, `os.LookupEnv("X")`
//!   - Java: `System.getenv("X")`, `System.getProperty("X")` (config)
//!   - C#: `Environment.GetEnvironmentVariable("X")`, `Configuration["X"]` (config)
//!   - C/C++: `getenv("X")`, `std::getenv("X")`, `secure_getenv("X")`
//!   - Ruby: `ENV["X"]`, `ENV['X']`, `ENV.fetch("X")`
//!   - PHP: `getenv("X")`, `$_ENV["X"]`, `$_SERVER["X"]`
//!   - Bash: `$VAR`, `${VAR}`, `export VAR=`, `printenv VAR` (UPPER_SNAKE only)
//!   - Swift: `ProcessInfo.processInfo.environment["X"]`
//!   - Lua: `os.getenv("X")`
//!   - Dart: `Platform.environment["X"]`, `String.fromEnvironment("X")`
//!   - Scala: `sys.env("X")`, `sys.env.get("X")`, `System.getenv("X")`
//!   - Elixir: `System.get_env("X")`, `System.fetch_env!("X")`
//!   - Julia: `ENV["X"]`, `get(ENV, "X", ...)`
//!   - Haskell: `getEnv "X"`, `lookupEnv "X"`
//!   - Zig: `std.process.getEnvVarOwned(alloc, "X")`
//!   - generic: `settings.X`, `config["X"]` (lower confidence)
//!
//! Secret heuristic: if the key name matches `/(KEY|SECRET|TOKEN|PASSWORD|
//! CREDENTIAL)/i`, an additional `REFERENCES_SECRET` edge is emitted.
//!
//! IMPORTANT: only the key *name* is ever captured — never a secret *value*.

use crate::graph::{EdgeRelation, GraphBuilder, GraphEdge, GraphNode};
use crate::parser::{ElementKind, ParseResult};
use regex::Regex;
use std::collections::HashSet;
use std::sync::OnceLock;

/// Which kind of read a hit represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigKind {
    /// An environment variable read (`READS_ENV_VAR`, node kind `envvar`).
    Env,
    /// A generic config-key read (`READS_CONFIG`, node kind `configkey`).
    Config,
}

/// A single detected config/env read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigHit {
    /// The captured key NAME (never a value).
    pub key: String,
    /// 1-indexed source line of the read.
    pub line: usize,
    pub kind: ConfigKind,
}

struct Patterns {
    rust: Vec<(Regex, ConfigKind)>,
    js: Vec<(Regex, ConfigKind)>,
    py: Vec<(Regex, ConfigKind)>,
    go: Vec<(Regex, ConfigKind)>,
    java: Vec<(Regex, ConfigKind)>,
    csharp: Vec<(Regex, ConfigKind)>,
    c_cpp: Vec<(Regex, ConfigKind)>,
    ruby: Vec<(Regex, ConfigKind)>,
    php: Vec<(Regex, ConfigKind)>,
    bash: Vec<(Regex, ConfigKind)>,
    swift: Vec<(Regex, ConfigKind)>,
    lua: Vec<(Regex, ConfigKind)>,
    dart: Vec<(Regex, ConfigKind)>,
    scala: Vec<(Regex, ConfigKind)>,
    elixir: Vec<(Regex, ConfigKind)>,
    julia: Vec<(Regex, ConfigKind)>,
    haskell: Vec<(Regex, ConfigKind)>,
    zig: Vec<(Regex, ConfigKind)>,
    generic: Vec<(Regex, ConfigKind)>,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("config_resolver: invalid built-in regex")
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        rust: vec![
            // std::env::var("X") / env::var("X") / env::var_os("X")
            (re(r#"env::var(?:_os)?\s*\(\s*"([^"]+)""#), ConfigKind::Env),
            // env!("X")  — \b keeps this from also firing inside option_env!
            (re(r#"\benv!\s*\(\s*"([^"]+)""#), ConfigKind::Env),
            // option_env!("X")
            (re(r#"option_env!\s*\(\s*"([^"]+)""#), ConfigKind::Env),
        ],
        js: vec![
            (
                re(r#"process\.env\.([A-Za-z_][A-Za-z0-9_]*)"#),
                ConfigKind::Env,
            ),
            (
                re(r#"process\.env\[\s*['"]([^'"]+)['"]\s*\]"#),
                ConfigKind::Env,
            ),
            (
                re(r#"import\.meta\.env\.([A-Za-z_][A-Za-z0-9_]*)"#),
                ConfigKind::Env,
            ),
            (
                re(r#"import\.meta\.env\[\s*['"]([^'"]+)['"]\s*\]"#),
                ConfigKind::Env,
            ),
        ],
        py: vec![
            (
                re(r#"os\.environ\[\s*['"]([^'"]+)['"]\s*\]"#),
                ConfigKind::Env,
            ),
            (
                re(r#"os\.environ\.get\(\s*['"]([^'"]+)['"]"#),
                ConfigKind::Env,
            ),
            (re(r#"os\.getenv\(\s*['"]([^'"]+)['"]"#), ConfigKind::Env),
        ],
        // Go: os.Getenv("X"), os.LookupEnv("X")
        go: vec![(
            re(r#"os\.(?:Getenv|LookupEnv)\(\s*"([^"]+)""#),
            ConfigKind::Env,
        )],
        // Java: System.getenv("X") (env), System.getProperty("X") (config)
        java: vec![
            (re(r#"System\.getenv\(\s*"([^"]+)""#), ConfigKind::Env),
            (
                re(r#"System\.getProperty\(\s*"([^"]+)""#),
                ConfigKind::Config,
            ),
        ],
        // C#: Environment.GetEnvironmentVariable("X") (env),
        //     (builder.)Configuration["X"] (config)
        csharp: vec![
            (
                re(r#"Environment\.GetEnvironmentVariable\(\s*"([^"]+)""#),
                ConfigKind::Env,
            ),
            (
                re(r#"Configuration\[\s*"([^"]+)"\s*\]"#),
                ConfigKind::Config,
            ),
        ],
        // C / C++: getenv("X"), std::getenv("X"), secure_getenv("X")
        c_cpp: vec![(
            re(r#"\b(?:std::)?(?:secure_)?getenv\s*\(\s*"([^"]+)""#),
            ConfigKind::Env,
        )],
        // Ruby: ENV["X"], ENV['X'], ENV.fetch("X")
        ruby: vec![
            (re(r#"\bENV\[\s*['"]([^'"]+)['"]\s*\]"#), ConfigKind::Env),
            (re(r#"\bENV\.fetch\(\s*['"]([^'"]+)['"]"#), ConfigKind::Env),
        ],
        // PHP: getenv("X"), $_ENV["X"], $_SERVER["X"]
        php: vec![
            (re(r#"getenv\(\s*['"]([^'"]+)['"]"#), ConfigKind::Env),
            (re(r#"\$_ENV\[\s*['"]([^'"]+)['"]\s*\]"#), ConfigKind::Env),
            (
                re(r#"\$_SERVER\[\s*['"]([^'"]+)['"]\s*\]"#),
                ConfigKind::Env,
            ),
        ],
        // Bash/shell: $VAR, ${VAR}, export VAR=, printenv VAR.
        // Restricted to UPPER_SNAKE names so ordinary lowercase `$var` reads
        // don't flood the graph.
        bash: vec![
            (re(r#"\bexport\s+([A-Z_][A-Z0-9_]*)\s*="#), ConfigKind::Env),
            (re(r#"\bprintenv\s+([A-Z_][A-Z0-9_]*)"#), ConfigKind::Env),
            (re(r#"\$\{?([A-Z_][A-Z0-9_]*)\}?"#), ConfigKind::Env),
        ],
        // Swift: ProcessInfo.processInfo.environment["X"]
        swift: vec![(re(r#"\.environment\[\s*"([^"]+)"\s*\]"#), ConfigKind::Env)],
        // Lua: os.getenv("X")
        lua: vec![(re(r#"os\.getenv\(\s*['"]([^'"]+)['"]"#), ConfigKind::Env)],
        // Dart: Platform.environment["X"], String.fromEnvironment("X")
        dart: vec![
            (
                re(r#"Platform\.environment\[\s*['"]([^'"]+)['"]\s*\]"#),
                ConfigKind::Env,
            ),
            (
                re(r#"String\.fromEnvironment\(\s*['"]([^'"]+)['"]"#),
                ConfigKind::Env,
            ),
        ],
        // Scala: sys.env("X"), sys.env.get("X"), System.getenv("X")
        scala: vec![
            (re(r#"sys\.env\.get\(\s*"([^"]+)""#), ConfigKind::Env),
            (re(r#"sys\.env\(\s*"([^"]+)""#), ConfigKind::Env),
            (re(r#"System\.getenv\(\s*"([^"]+)""#), ConfigKind::Env),
        ],
        // Elixir: System.get_env("X"), System.fetch_env!("X")
        elixir: vec![
            (re(r#"System\.get_env\(\s*"([^"]+)""#), ConfigKind::Env),
            (re(r#"System\.fetch_env!\(\s*"([^"]+)""#), ConfigKind::Env),
        ],
        // Julia: ENV["X"], get(ENV, "X", ...)
        julia: vec![
            (re(r#"\bENV\[\s*"([^"]+)"\s*\]"#), ConfigKind::Env),
            (re(r#"\bget\(\s*ENV\s*,\s*"([^"]+)""#), ConfigKind::Env),
        ],
        // Haskell: getEnv "X", lookupEnv "X"
        haskell: vec![
            (re(r#"\bgetEnv\s+"([^"]+)""#), ConfigKind::Env),
            (re(r#"\blookupEnv\s+"([^"]+)""#), ConfigKind::Env),
        ],
        // Zig: std.process.getEnvVarOwned(allocator, "X")
        zig: vec![(re(r#"getEnvVarOwned\([^"]*"([^"]+)""#), ConfigKind::Env)],
        generic: vec![
            (
                re(r#"\bsettings\.([A-Za-z_][A-Za-z0-9_]*)"#),
                ConfigKind::Config,
            ),
            (
                re(r#"\bconfig\[\s*['"]([^'"]+)['"]\s*\]"#),
                ConfigKind::Config,
            ),
        ],
    })
}

fn file_ext(file_path: &str) -> String {
    file_path
        .rsplit('.')
        .next()
        .filter(|e| !e.contains('/') && !e.contains('\\'))
        .unwrap_or("")
        .to_lowercase()
}

/// The language-specific pattern set for a file, plus the generic pass (which
/// applies to every language).
fn patterns_for(file_path: &str) -> Vec<&'static (Regex, ConfigKind)> {
    let p = patterns();
    let mut out: Vec<&'static (Regex, ConfigKind)> = Vec::new();
    match file_ext(file_path).as_str() {
        "rs" => out.extend(p.rust.iter()),
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "astro" => out.extend(p.js.iter()),
        "py" => out.extend(p.py.iter()),
        "go" => out.extend(p.go.iter()),
        "java" => out.extend(p.java.iter()),
        "cs" => out.extend(p.csharp.iter()),
        "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => out.extend(p.c_cpp.iter()),
        "rb" => out.extend(p.ruby.iter()),
        "php" => out.extend(p.php.iter()),
        "sh" | "bash" | "zsh" | "ksh" => out.extend(p.bash.iter()),
        "swift" => out.extend(p.swift.iter()),
        "lua" => out.extend(p.lua.iter()),
        "dart" => out.extend(p.dart.iter()),
        "scala" | "sc" => out.extend(p.scala.iter()),
        "ex" | "exs" => out.extend(p.elixir.iter()),
        "jl" => out.extend(p.julia.iter()),
        "hs" => out.extend(p.haskell.iter()),
        "zig" => out.extend(p.zig.iter()),
        _ => {}
    }
    out.extend(p.generic.iter());
    out
}

/// True when a key name looks like a secret.
pub fn is_secret(key: &str) -> bool {
    static SEC: OnceLock<Regex> = OnceLock::new();
    SEC.get_or_init(|| Regex::new(r"(?i)(KEY|SECRET|TOKEN|PASSWORD|CREDENTIAL)").unwrap())
        .is_match(key)
}

/// Pure scan: extract every config/env read from `content`. No graph state —
/// easy to unit test.
pub fn scan_source(file_path: &str, content: &str) -> Vec<ConfigHit> {
    let pats = patterns_for(file_path);
    let mut hits = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        for (regex, kind) in &pats {
            for caps in regex.captures_iter(line) {
                let Some(m) = caps.get(1) else { continue };
                let key = m.as_str().to_string();
                if key.is_empty() {
                    continue;
                }
                // Drop obvious method-call captures for the generic `settings.X`
                // pass (e.g. `settings.get(...)`), which would otherwise record
                // the method name as a config key.
                if *kind == ConfigKind::Config {
                    let whole = caps.get(0).unwrap();
                    if line[whole.end()..].starts_with('(') {
                        continue;
                    }
                }
                hits.push(ConfigHit {
                    key,
                    line: line_no,
                    kind: *kind,
                });
            }
        }
    }
    hits
}

fn is_callable(kind: ElementKind) -> bool {
    matches!(
        kind,
        ElementKind::Function | ElementKind::Method | ElementKind::Route
    )
}

/// Node id of the innermost function/method that lexically encloses `line`, or
/// the file node id when the read is at module scope.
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

/// The stable node id + graph `kind` string for a hit's target.
fn target_of(hit: &ConfigHit) -> (String, &'static str) {
    match hit.kind {
        ConfigKind::Env => (format!("env:{}", hit.key), "envvar"),
        ConfigKind::Config => (format!("config:{}", hit.key), "configkey"),
    }
}

#[allow(clippy::type_complexity)]
fn push_edge(
    edges: &mut Vec<GraphEdge>,
    seen: &mut HashSet<(String, String, &'static str)>,
    source_id: &str,
    target_id: &str,
    relation: EdgeRelation,
    key: &str,
    line: usize,
) {
    let sig = (
        source_id.to_string(),
        target_id.to_string(),
        relation.as_str(),
    );
    if seen.insert(sig) {
        edges.push(GraphEdge {
            source_id: source_id.to_string(),
            target_id: target_id.to_string(),
            relation,
            target_name: Some(key.to_string()),
            call_line: line,
        });
    }
}

/// Resolve config/env reads in one parsed file into graph nodes + edges, ready
/// to be appended to that file's `GraphChanges`.
pub fn resolve(
    file_path: &str,
    content: &str,
    parse: &ParseResult,
    builder: &GraphBuilder,
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut seen_nodes: HashSet<String> = HashSet::new();
    let mut seen_edges: HashSet<(String, String, &'static str)> = HashSet::new();

    for hit in scan_source(file_path, content) {
        let source_id = enclosing_id(file_path, hit.line, parse, builder);
        let (target_id, node_kind) = target_of(&hit);

        if seen_nodes.insert(target_id.clone()) {
            nodes.push(GraphNode {
                id: target_id.clone(),
                name: hit.key.clone(),
                kind: node_kind.to_string(),
                file_path: file_path.to_string(),
                ..Default::default()
            });
        }

        let relation = match hit.kind {
            ConfigKind::Env => EdgeRelation::ReadsEnvVar,
            ConfigKind::Config => EdgeRelation::ReadsConfig,
        };
        push_edge(
            &mut edges,
            &mut seen_edges,
            &source_id,
            &target_id,
            relation,
            &hit.key,
            hit.line,
        );

        if is_secret(&hit.key) {
            push_edge(
                &mut edges,
                &mut seen_edges,
                &source_id,
                &target_id,
                EdgeRelation::ReferencesSecret,
                &hit.key,
                hit.line,
            );
        }
    }

    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Language;
    use crate::parser::CodeElement;

    fn keys(hits: &[ConfigHit]) -> Vec<String> {
        hits.iter().map(|h| h.key.clone()).collect()
    }

    #[test]
    fn config_scan_rust_env_forms() {
        let src = r#"
fn boot() {
    let a = std::env::var("DATABASE_URL").unwrap();
    let b = env::var("PORT").ok();
    let c = env!("CARGO_PKG_VERSION");
    let d = option_env!("OPTIONAL_FLAG");
}
"#;
        let hits = scan_source("src/main.rs", src);
        let k = keys(&hits);
        assert!(k.contains(&"DATABASE_URL".to_string()));
        assert!(k.contains(&"PORT".to_string()));
        assert!(k.contains(&"CARGO_PKG_VERSION".to_string()));
        assert!(k.contains(&"OPTIONAL_FLAG".to_string()));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_js_env_forms() {
        let src = r#"
export function cfg() {
  const a = process.env.API_KEY;
  const b = process.env["NODE_ENV"];
  const c = import.meta.env.VITE_URL;
}
"#;
        let k = keys(&scan_source("web/app.ts", src));
        assert!(k.contains(&"API_KEY".to_string()));
        assert!(k.contains(&"NODE_ENV".to_string()));
        assert!(k.contains(&"VITE_URL".to_string()));
    }

    #[test]
    fn config_scan_python_env_forms() {
        let src = r#"
def load():
    a = os.environ["SECRET_TOKEN"]
    b = os.environ.get("HOST")
    c = os.getenv("TIMEOUT")
"#;
        let k = keys(&scan_source("svc/load.py", src));
        assert!(k.contains(&"SECRET_TOKEN".to_string()));
        assert!(k.contains(&"HOST".to_string()));
        assert!(k.contains(&"TIMEOUT".to_string()));
    }

    #[test]
    fn config_generic_pass_and_method_call_filter() {
        let src = r#"
fn use_cfg() {
    let a = settings.MAX_RETRIES;
    let b = config["region"];
    let c = settings.get("ignored");
}
"#;
        let hits = scan_source("src/x.rs", src);
        let k = keys(&hits);
        assert!(k.contains(&"MAX_RETRIES".to_string()));
        assert!(k.contains(&"region".to_string()));
        // `settings.get(...)` is a method call, not a config key.
        assert!(!k.contains(&"get".to_string()));
        assert!(
            hits.iter()
                .filter(|h| h.key == "MAX_RETRIES" || h.key == "region")
                .all(|h| h.kind == ConfigKind::Config)
        );
    }

    #[test]
    fn config_secret_heuristic() {
        assert!(is_secret("API_KEY"));
        assert!(is_secret("stripe_secret"));
        assert!(is_secret("ACCESS_TOKEN"));
        assert!(is_secret("db_password"));
        assert!(is_secret("aws_credential"));
        assert!(!is_secret("HOST"));
        assert!(!is_secret("PORT"));
        assert!(!is_secret("MAX_RETRIES"));
    }

    fn has(hits: &[ConfigHit], key: &str) -> bool {
        hits.iter().any(|h| h.key == key)
    }

    #[test]
    fn config_scan_go_env_forms() {
        let src = r#"
func boot() {
    a := os.Getenv("DATABASE_URL")
    b, ok := os.LookupEnv("API_TOKEN")
}
"#;
        let hits = scan_source("cmd/main.go", src);
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "API_TOKEN"));
        assert!(is_secret("API_TOKEN"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_java_env_forms() {
        let src = r#"
void boot() {
    String a = System.getenv("DATABASE_URL");
    String b = System.getProperty("app.timeout");
}
"#;
        let hits = scan_source("Main.java", src);
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "app.timeout"));
        assert!(
            hits.iter()
                .any(|h| h.key == "DATABASE_URL" && h.kind == ConfigKind::Env)
        );
        assert!(
            hits.iter()
                .any(|h| h.key == "app.timeout" && h.kind == ConfigKind::Config)
        );
    }

    #[test]
    fn config_scan_csharp_env_forms() {
        let src = r#"
void Boot() {
    var a = Environment.GetEnvironmentVariable("STRIPE_SECRET");
    var b = builder.Configuration["ConnectionStrings:Default"];
}
"#;
        let hits = scan_source("Program.cs", src);
        assert!(has(&hits, "STRIPE_SECRET"));
        assert!(has(&hits, "ConnectionStrings:Default"));
        assert!(is_secret("STRIPE_SECRET"));
        assert!(
            hits.iter()
                .any(|h| h.key == "STRIPE_SECRET" && h.kind == ConfigKind::Env)
        );
        assert!(
            hits.iter()
                .any(|h| h.key == "ConnectionStrings:Default" && h.kind == ConfigKind::Config)
        );
    }

    #[test]
    fn config_scan_c_cpp_env_forms() {
        let src = r#"
int main() {
    const char* a = getenv("HOME");
    const char* b = std::getenv("PATH");
    const char* c = secure_getenv("API_KEY");
}
"#;
        let hits = scan_source("app.cpp", src);
        assert!(has(&hits, "HOME"));
        assert!(has(&hits, "PATH"));
        assert!(has(&hits, "API_KEY"));
        assert!(is_secret("API_KEY"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_ruby_env_forms() {
        let src = r#"
def boot
  a = ENV["DATABASE_URL"]
  b = ENV['RAILS_ENV']
  c = ENV.fetch("SECRET_KEY_BASE")
end
"#;
        let hits = scan_source("config/boot.rb", src);
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "RAILS_ENV"));
        assert!(has(&hits, "SECRET_KEY_BASE"));
        assert!(is_secret("SECRET_KEY_BASE"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_php_env_forms() {
        let src = r#"
<?php
function boot() {
    $a = getenv("DB_HOST");
    $b = $_ENV["APP_SECRET"];
    $c = $_SERVER["HTTP_HOST"];
}
"#;
        let hits = scan_source("src/boot.php", src);
        assert!(has(&hits, "DB_HOST"));
        assert!(has(&hits, "APP_SECRET"));
        assert!(has(&hits, "HTTP_HOST"));
        assert!(is_secret("APP_SECRET"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_bash_env_forms() {
        let src = r#"
#!/usr/bin/env bash
export DEPLOY_TOKEN=abc
echo "$DATABASE_URL"
region=${AWS_REGION}
printenv PATH
lower=$ignored
"#;
        let hits = scan_source("deploy.sh", src);
        assert!(has(&hits, "DEPLOY_TOKEN"));
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "AWS_REGION"));
        assert!(has(&hits, "PATH"));
        // lowercase `$ignored` must not be captured.
        assert!(!has(&hits, "ignored"));
        assert!(is_secret("DEPLOY_TOKEN"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_swift_env_forms() {
        let src = r#"
func boot() {
    let a = ProcessInfo.processInfo.environment["API_KEY"]
}
"#;
        let hits = scan_source("Sources/App/boot.swift", src);
        assert!(has(&hits, "API_KEY"));
        assert!(is_secret("API_KEY"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_lua_env_forms() {
        let src = r#"
local function boot()
    local a = os.getenv("HOME")
    local b = os.getenv('SESSION_SECRET')
end
"#;
        let hits = scan_source("init.lua", src);
        assert!(has(&hits, "HOME"));
        assert!(has(&hits, "SESSION_SECRET"));
        assert!(is_secret("SESSION_SECRET"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_dart_env_forms() {
        let src = r#"
void boot() {
  final a = Platform.environment["DATABASE_URL"];
  const b = String.fromEnvironment("API_TOKEN");
}
"#;
        let hits = scan_source("lib/boot.dart", src);
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "API_TOKEN"));
        assert!(is_secret("API_TOKEN"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_scala_env_forms() {
        let src = r#"
def boot(): Unit = {
  val a = sys.env("DATABASE_URL")
  val b = sys.env.get("APP_SECRET")
  val c = System.getenv("PORT")
}
"#;
        let hits = scan_source("Boot.scala", src);
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "APP_SECRET"));
        assert!(has(&hits, "PORT"));
        assert!(is_secret("APP_SECRET"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_elixir_env_forms() {
        let src = r#"
def boot do
  a = System.get_env("DATABASE_URL")
  b = System.fetch_env!("SECRET_KEY_BASE")
end
"#;
        let hits = scan_source("lib/boot.ex", src);
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "SECRET_KEY_BASE"));
        assert!(is_secret("SECRET_KEY_BASE"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_julia_env_forms() {
        let src = r#"
function boot()
    a = ENV["DATABASE_URL"]
    b = get(ENV, "API_TOKEN", "")
end
"#;
        let hits = scan_source("src/boot.jl", src);
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "API_TOKEN"));
        assert!(is_secret("API_TOKEN"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_haskell_env_forms() {
        let src = r#"
boot :: IO ()
boot = do
  a <- getEnv "DATABASE_URL"
  b <- lookupEnv "API_SECRET"
  return ()
"#;
        let hits = scan_source("src/Boot.hs", src);
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "API_SECRET"));
        assert!(is_secret("API_SECRET"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_scan_zig_env_forms() {
        let src = r#"
pub fn boot() void {
    const a = std.process.getEnvVarOwned(allocator, "DATABASE_URL");
    const b = std.process.getEnvVarOwned(allocator, "API_KEY");
}
"#;
        let hits = scan_source("src/boot.zig", src);
        assert!(has(&hits, "DATABASE_URL"));
        assert!(has(&hits, "API_KEY"));
        assert!(is_secret("API_KEY"));
        assert!(hits.iter().all(|h| h.kind == ConfigKind::Env));
    }

    #[test]
    fn config_resolve_emits_nodes_edges_with_secret() {
        let content = r#"
fn connect() {
    let key = std::env::var("STRIPE_API_KEY").unwrap();
    let host = env::var("DB_HOST").unwrap();
}
"#;
        let parse = ParseResult {
            file_path: "src/svc.rs".to_string(),
            language: Language::Rust,
            elements: vec![CodeElement {
                name: "connect".to_string(),
                kind: ElementKind::Function,
                start_line: 2,
                end_line: 5,
                ..Default::default()
            }],
            imports: vec![],
            calls: vec![],
        };
        let builder = GraphBuilder::new();
        let (nodes, edges) = resolve("src/svc.rs", content, &parse, &builder);

        // Two distinct key nodes.
        assert!(
            nodes
                .iter()
                .any(|n| n.id == "env:STRIPE_API_KEY" && n.kind == "envvar")
        );
        assert!(
            nodes
                .iter()
                .any(|n| n.id == "env:DB_HOST" && n.kind == "envvar")
        );

        // READS_ENV_VAR edge from the enclosing function to each key.
        let src_id = builder.node_id_for("src/svc.rs", &parse.elements[0], &parse.elements);
        assert!(edges.iter().any(|e| e.source_id == src_id
            && e.target_id == "env:STRIPE_API_KEY"
            && e.relation == EdgeRelation::ReadsEnvVar));

        // The secret-looking key also gets a REFERENCES_SECRET edge; DB_HOST does not.
        assert!(
            edges.iter().any(|e| e.target_id == "env:STRIPE_API_KEY"
                && e.relation == EdgeRelation::ReferencesSecret)
        );
        assert!(
            !edges
                .iter()
                .any(|e| e.target_id == "env:DB_HOST"
                    && e.relation == EdgeRelation::ReferencesSecret)
        );
    }
}
