//! Dependency / SBOM resolver — the "what does this depend on" graph layer (#13).
//!
//! Reads a repository's package manifests and produces a flat software
//! bill-of-materials: every declared third-party dependency with its version,
//! ecosystem, and whether it is a dev/build-only dependency. This feeds the audit
//! deliverable (supply-chain surface) and a future license/CVE guard.
//!
//! Manifests understood (best-effort, tolerant of partial/malformed input):
//!   - `Cargo.toml`            (cargo)   [dependencies] / [dev-dependencies] / [build-dependencies]
//!   - `package.json`          (npm)     dependencies / devDependencies
//!   - `requirements.txt`      (pypi)    line-based `pkg==ver`
//!   - `pyproject.toml`        (pypi)    [project].dependencies or [tool.poetry.dependencies]
//!   - `go.mod`                (go)      require blocks
//!   - `Gemfile`               (rubygems) `gem 'name', 'ver'`
//!   - `composer.json`         (composer) require / require-dev
//!
//! Computed on demand — manifests are few and small, and always-fresh beats a
//! stale persisted edge. The pure parsers below take file contents; `scan_root`
//! does the file I/O.

use std::path::Path;

/// One declared third-party dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub name: String,
    /// The version constraint as declared (`^1.2`, `1.0.*`, `v1.4.0`, or empty).
    pub version: String,
    /// Package ecosystem: cargo/npm/pypi/go/rubygems/composer.
    pub ecosystem: &'static str,
    /// True for dev/test/build-only dependencies.
    pub dev: bool,
    /// The manifest file this came from (repo-relative).
    pub manifest: String,
}

/// The manifest file names we look for at the repository root.
pub const MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "requirements.txt",
    "pyproject.toml",
    "go.mod",
    "Gemfile",
    "composer.json",
];

/// Scan a repository root for known manifests and collect every dependency.
/// Missing or unreadable manifests are silently skipped.
pub fn scan_root(root: &Path) -> Vec<Dependency> {
    let mut out = Vec::new();
    for name in MANIFESTS {
        let path = root.join(name);
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        out.extend(parse_manifest(name, &content));
    }
    out
}

/// Dispatch to the right parser by manifest file name.
pub fn parse_manifest(name: &str, content: &str) -> Vec<Dependency> {
    match name {
        "Cargo.toml" => parse_cargo(content),
        "package.json" => parse_package_json(content, "npm"),
        "requirements.txt" => parse_requirements(content),
        "pyproject.toml" => parse_pyproject(content),
        "go.mod" => parse_go_mod(content),
        "Gemfile" => parse_gemfile(content),
        "composer.json" => parse_composer(content),
        _ => Vec::new(),
    }
}

fn parse_cargo(content: &str) -> Vec<Dependency> {
    let val: toml::Value = match content.parse() {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for (table, dev) in [
        ("dependencies", false),
        ("dev-dependencies", true),
        ("build-dependencies", true),
    ] {
        if let Some(deps) = val.get(table).and_then(|t| t.as_table()) {
            for (name, spec) in deps {
                let version = match spec {
                    toml::Value::String(s) => s.clone(),
                    toml::Value::Table(t) => t
                        .get("version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    _ => String::new(),
                };
                out.push(Dependency {
                    name: name.clone(),
                    version,
                    ecosystem: "cargo",
                    dev,
                    manifest: "Cargo.toml".to_string(),
                });
            }
        }
    }
    out
}

fn parse_package_json(content: &str, ecosystem: &'static str) -> Vec<Dependency> {
    let val: serde_json::Value = match serde_json::from_str(content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let manifest = if ecosystem == "composer" {
        "composer.json"
    } else {
        "package.json"
    };
    let mut out = Vec::new();
    let (prod_key, dev_key) = if ecosystem == "composer" {
        ("require", "require-dev")
    } else {
        ("dependencies", "devDependencies")
    };
    for (key, dev) in [(prod_key, false), (dev_key, true)] {
        if let Some(obj) = val.get(key).and_then(|d| d.as_object()) {
            for (name, ver) in obj {
                // composer meta-requirements (`php`, `ext-*`) are not packages.
                if ecosystem == "composer" && (name == "php" || name.starts_with("ext-")) {
                    continue;
                }
                out.push(Dependency {
                    name: name.clone(),
                    version: ver.as_str().unwrap_or("").to_string(),
                    ecosystem,
                    dev,
                    manifest: manifest.to_string(),
                });
            }
        }
    }
    out
}

fn parse_composer(content: &str) -> Vec<Dependency> {
    parse_package_json(content, "composer")
}

fn parse_requirements(content: &str) -> Vec<Dependency> {
    let mut out = Vec::new();
    for raw in content.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() || line.starts_with('-') {
            continue; // skip options like -r other.txt / -e .
        }
        // Split off an environment marker (`; python_version < "3.8"`).
        let line = line.split(';').next().unwrap_or(line).trim();
        // name<op>version — find the first version operator.
        let (name, version) = match line.find(['=', '>', '<', '~', '!']) {
            Some(i) => (line[..i].trim(), line[i..].trim()),
            None => (line, ""),
        };
        // Strip extras: `pkg[extra]`.
        let name = name.split('[').next().unwrap_or(name).trim();
        if name.is_empty() {
            continue;
        }
        out.push(Dependency {
            name: name.to_string(),
            version: version.to_string(),
            ecosystem: "pypi",
            dev: false,
            manifest: "requirements.txt".to_string(),
        });
    }
    out
}

fn parse_pyproject(content: &str) -> Vec<Dependency> {
    let val: toml::Value = match content.parse() {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();

    // PEP 621: [project].dependencies = ["pkg>=1.0", ...]
    if let Some(deps) = val
        .get("project")
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_array())
    {
        for d in deps {
            if let Some(spec) = d.as_str() {
                let (name, version) = split_pep508(spec);
                out.push(Dependency {
                    name,
                    version,
                    ecosystem: "pypi",
                    dev: false,
                    manifest: "pyproject.toml".to_string(),
                });
            }
        }
    }

    // Poetry: [tool.poetry.dependencies] = { pkg = "^1.0", ... }
    if let Some(deps) = val
        .get("tool")
        .and_then(|t| t.get("poetry"))
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_table())
    {
        for (name, spec) in deps {
            if name == "python" {
                continue;
            }
            let version = match spec {
                toml::Value::String(s) => s.clone(),
                toml::Value::Table(t) => t
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                _ => String::new(),
            };
            out.push(Dependency {
                name: name.clone(),
                version,
                ecosystem: "pypi",
                dev: false,
                manifest: "pyproject.toml".to_string(),
            });
        }
    }
    out
}

/// Split a PEP 508 requirement (`pkg[extra]>=1.0; marker`) into (name, version).
fn split_pep508(spec: &str) -> (String, String) {
    let spec = spec.split(';').next().unwrap_or(spec).trim();
    let (name, version) = match spec.find(['=', '>', '<', '~', '!', ' ', '(']) {
        Some(i) => (spec[..i].trim(), spec[i..].trim()),
        None => (spec, ""),
    };
    let name = name.split('[').next().unwrap_or(name).trim();
    (name.to_string(), version.to_string())
}

fn parse_go_mod(content: &str) -> Vec<Dependency> {
    let mut out = Vec::new();
    let mut in_block = false;
    for raw in content.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("require (") {
            in_block = true;
            continue;
        }
        if in_block {
            if line == ")" {
                in_block = false;
                continue;
            }
            push_go_require(line, &mut out);
        } else if let Some(rest) = line.strip_prefix("require ") {
            push_go_require(rest.trim(), &mut out);
        }
    }
    out
}

fn push_go_require(line: &str, out: &mut Vec<Dependency>) {
    let mut parts = line.split_whitespace();
    if let (Some(name), version) = (parts.next(), parts.next()) {
        out.push(Dependency {
            name: name.to_string(),
            version: version.unwrap_or("").to_string(),
            ecosystem: "go",
            dev: false,
            manifest: "go.mod".to_string(),
        });
    }
}

fn parse_gemfile(content: &str) -> Vec<Dependency> {
    let mut out = Vec::new();
    for raw in content.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        let rest = match line.strip_prefix("gem ") {
            Some(r) => r.trim(),
            None => continue,
        };
        // gem 'name', '~> 1.2', group: :test
        let mut toks = rest.split(',');
        let name = toks
            .next()
            .map(|t| t.trim().trim_matches(['\'', '"']).to_string())
            .unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        // A following bare quoted token is the version (not a `key: value` option).
        let version = toks
            .clone()
            .map(|t| t.trim())
            .find(|t| (t.starts_with('\'') || t.starts_with('"')) && !t.contains(':'))
            .map(|t| t.trim_matches(['\'', '"']).to_string())
            .unwrap_or_default();
        let dev = rest.contains(":test") || rest.contains(":development");
        out.push(Dependency {
            name,
            version,
            ecosystem: "rubygems",
            dev,
            manifest: "Gemfile".to_string(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(deps: &'a [Dependency], name: &str) -> Option<&'a Dependency> {
        deps.iter().find(|d| d.name == name)
    }

    #[test]
    fn cargo_string_and_table_versions() {
        let src = "[dependencies]\nserde = \"1.0\"\ntokio = { version = \"1.35\", features = [\"full\"] }\n[dev-dependencies]\ntempfile = \"3\"\n";
        let d = parse_cargo(src);
        assert_eq!(find(&d, "serde").unwrap().version, "1.0");
        assert_eq!(find(&d, "tokio").unwrap().version, "1.35");
        assert!(find(&d, "tempfile").unwrap().dev, "dev-dep flagged");
        assert!(!find(&d, "serde").unwrap().dev);
    }

    #[test]
    fn package_json_prod_and_dev() {
        let src = r#"{"dependencies":{"react":"^18.2.0"},"devDependencies":{"vitest":"^1.0.0"}}"#;
        let d = parse_package_json(src, "npm");
        assert_eq!(find(&d, "react").unwrap().version, "^18.2.0");
        assert!(find(&d, "vitest").unwrap().dev);
    }

    #[test]
    fn composer_skips_php_and_ext() {
        let src = r#"{"require":{"php":">=8.1","monolog/monolog":"^3.0","ext-json":"*"}}"#;
        let d = parse_composer(src);
        assert!(find(&d, "monolog/monolog").is_some());
        assert!(find(&d, "php").is_none(), "php meta skipped");
        assert!(find(&d, "ext-json").is_none(), "ext-* skipped");
    }

    #[test]
    fn requirements_operators_and_extras() {
        let src = "# comment\nrequests==2.31.0\nflask>=2.0\nuvicorn[standard]==0.27\n-r other.txt\ndjango ; python_version > '3'\n";
        let d = parse_requirements(src);
        assert_eq!(find(&d, "requests").unwrap().version, "==2.31.0");
        assert_eq!(find(&d, "flask").unwrap().version, ">=2.0");
        assert!(find(&d, "uvicorn").is_some(), "extras stripped from name");
        assert!(find(&d, "django").is_some(), "env marker stripped");
        assert!(find(&d, "-r other.txt").is_none(), "-r option skipped");
    }

    #[test]
    fn pyproject_pep621_and_poetry() {
        let pep621 = "[project]\ndependencies = [\"httpx>=0.27\", \"click\"]\n";
        let d = parse_pyproject(pep621);
        assert_eq!(find(&d, "httpx").unwrap().version, ">=0.27");
        assert_eq!(find(&d, "click").unwrap().version, "");

        let poetry = "[tool.poetry.dependencies]\npython = \"^3.11\"\nfastapi = \"^0.110\"\n";
        let d = parse_pyproject(poetry);
        assert_eq!(find(&d, "fastapi").unwrap().version, "^0.110");
        assert!(find(&d, "python").is_none(), "python constraint skipped");
    }

    #[test]
    fn go_mod_block_and_single() {
        let src = "module x\n\ngo 1.22\n\nrequire (\n\tgithub.com/gin-gonic/gin v1.9.1\n\tgolang.org/x/sync v0.6.0 // indirect\n)\n\nrequire github.com/spf13/cobra v1.8.0\n";
        let d = parse_go_mod(src);
        assert_eq!(
            find(&d, "github.com/gin-gonic/gin").unwrap().version,
            "v1.9.1"
        );
        assert_eq!(find(&d, "golang.org/x/sync").unwrap().version, "v0.6.0");
        assert_eq!(
            find(&d, "github.com/spf13/cobra").unwrap().version,
            "v1.8.0"
        );
    }

    #[test]
    fn gemfile_name_version_and_group() {
        let src = "source 'https://rubygems.org'\ngem 'rails', '~> 7.1'\ngem 'rspec', group: :test\ngem 'pg'\n";
        let d = parse_gemfile(src);
        assert_eq!(find(&d, "rails").unwrap().version, "~> 7.1");
        assert!(find(&d, "rspec").unwrap().dev, "test group => dev");
        assert_eq!(find(&d, "pg").unwrap().version, "");
    }

    #[test]
    fn dispatch_unknown_manifest_is_empty() {
        assert!(parse_manifest("Makefile", "all:\n").is_empty());
    }
}
