//! Configuration for the code graph watcher.

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub watch_path: PathBuf,
    pub redis_host: String,
    pub redis_port: u16,
    pub graph_name: String,
    pub flush_interval_ms: u64,
    pub exclude_patterns: Vec<String>,
}

impl Config {
    pub fn redis_url(&self) -> String {
        format!("redis://{}:{}", self.redis_host, self.redis_port)
    }
}

/// Supported languages for parsing
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Python,
    JavaScript,
    TypeScript,
    Tsx, // TypeScript with JSX
    Rust,
    Go,
    Php,
    CSharp,
    Java,
    C,
    Cpp,
    Ruby,
    Bash,
    Haskell,
    Julia,
    Elixir,
    Swift,
    Lua,
    Dart,
    Scala,
    Zig,
    // File-based routing only (no tree-sitter grammar) — emits a route node
    // derived from the file path and a HANDLES_ROUTE edge to the file.
    Astro,
    Unknown,
}

impl Language {
    pub fn from_extension(ext: &str) -> Self {
        match ext.to_lowercase().as_str() {
            "py" => Language::Python,
            "js" | "mjs" => Language::JavaScript,
            "jsx" => Language::Tsx, // JSX uses TSX grammar (superset)
            "ts" => Language::TypeScript,
            "tsx" => Language::Tsx,
            "rs" => Language::Rust,
            "go" => Language::Go,
            "php" => Language::Php,
            "cs" => Language::CSharp,
            "java" => Language::Java,
            "c" | "h" => Language::C,
            "cpp" | "cc" | "cxx" | "hpp" | "hxx" => Language::Cpp,
            "rb" => Language::Ruby,
            "sh" | "bash" => Language::Bash,
            "hs" | "lhs" => Language::Haskell,
            "jl" => Language::Julia,
            "ex" | "exs" => Language::Elixir,
            "swift" => Language::Swift,
            "lua" => Language::Lua,
            "dart" => Language::Dart,
            "scala" | "sc" => Language::Scala,
            "zig" => Language::Zig,
            "astro" => Language::Astro,
            _ => Language::Unknown,
        }
    }

    pub fn is_supported(&self) -> bool {
        !matches!(self, Language::Unknown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_config(host: &str, port: u16) -> Config {
        Config {
            watch_path: std::path::PathBuf::from("."),
            redis_host: host.to_string(),
            redis_port: port,
            graph_name: "test".to_string(),
            flush_interval_ms: 100,
            exclude_patterns: vec![],
        }
    }

    // ── Config::redis_url ─────────────────────────────────────────────────────

    #[test]
    fn redis_url_formats_correctly() {
        let c = make_config("localhost", 6379);
        assert_eq!(c.redis_url(), "redis://localhost:6379");
    }

    #[test]
    fn redis_url_custom_host_and_port() {
        let c = make_config("192.168.1.1", 6380);
        assert_eq!(c.redis_url(), "redis://192.168.1.1:6380");
    }

    // ── Language::from_extension ──────────────────────────────────────────────

    #[test]
    fn from_extension_py() {
        assert_eq!(Language::from_extension("py"), Language::Python);
    }

    #[test]
    fn from_extension_js() {
        assert_eq!(Language::from_extension("js"), Language::JavaScript);
    }

    #[test]
    fn from_extension_mjs() {
        assert_eq!(Language::from_extension("mjs"), Language::JavaScript);
    }

    #[test]
    fn from_extension_jsx() {
        assert_eq!(Language::from_extension("jsx"), Language::Tsx);
    }

    #[test]
    fn from_extension_ts() {
        assert_eq!(Language::from_extension("ts"), Language::TypeScript);
    }

    #[test]
    fn from_extension_tsx() {
        assert_eq!(Language::from_extension("tsx"), Language::Tsx);
    }

    #[test]
    fn from_extension_rs() {
        assert_eq!(Language::from_extension("rs"), Language::Rust);
    }

    #[test]
    fn from_extension_go() {
        assert_eq!(Language::from_extension("go"), Language::Go);
    }

    #[test]
    fn from_extension_php() {
        assert_eq!(Language::from_extension("php"), Language::Php);
    }

    #[test]
    fn from_extension_cs() {
        assert_eq!(Language::from_extension("cs"), Language::CSharp);
    }

    #[test]
    fn from_extension_java() {
        assert_eq!(Language::from_extension("java"), Language::Java);
    }

    #[test]
    fn from_extension_c() {
        assert_eq!(Language::from_extension("c"), Language::C);
        assert_eq!(Language::from_extension("h"), Language::C);
    }

    #[test]
    fn from_extension_cpp() {
        assert_eq!(Language::from_extension("cpp"), Language::Cpp);
        assert_eq!(Language::from_extension("cc"), Language::Cpp);
        assert_eq!(Language::from_extension("cxx"), Language::Cpp);
        assert_eq!(Language::from_extension("hpp"), Language::Cpp);
        assert_eq!(Language::from_extension("hxx"), Language::Cpp);
    }

    #[test]
    fn from_extension_ruby() {
        assert_eq!(Language::from_extension("rb"), Language::Ruby);
    }

    #[test]
    fn from_extension_bash() {
        assert_eq!(Language::from_extension("sh"), Language::Bash);
        assert_eq!(Language::from_extension("bash"), Language::Bash);
    }

    #[test]
    fn from_extension_unknown() {
        assert_eq!(Language::from_extension("txt"), Language::Unknown);
        assert_eq!(Language::from_extension(""), Language::Unknown);
        assert_eq!(Language::from_extension("json"), Language::Unknown);
    }

    #[test]
    fn from_extension_case_insensitive() {
        assert_eq!(Language::from_extension("PY"), Language::Python);
        assert_eq!(Language::from_extension("RS"), Language::Rust);
        assert_eq!(Language::from_extension("TS"), Language::TypeScript);
    }

    // ── Language::is_supported ────────────────────────────────────────────────

    #[test]
    fn is_supported_known_languages() {
        for lang in [
            Language::Python,
            Language::JavaScript,
            Language::TypeScript,
            Language::Tsx,
            Language::Rust,
            Language::Go,
            Language::Php,
            Language::CSharp,
            Language::Java,
            Language::C,
            Language::Cpp,
            Language::Ruby,
            Language::Bash,
        ] {
            assert!(lang.is_supported(), "{:?} should be supported", lang);
        }
    }

    #[test]
    fn is_supported_unknown_is_false() {
        assert!(!Language::Unknown.is_supported());
    }
}
