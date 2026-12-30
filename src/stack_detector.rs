//! Repo stack detector — reads the small fingerprint files at the root
//! (Cargo.toml, package.json, pyproject.toml, go.mod, pubspec.yaml) and
//! returns the stack tags relevant to that repo. Pure function; no HTTP,
//! no DB. Consumed by `gng skill recommend` and (later) `code_plan`.
//!
//! Confidence isn't a probability — it's a rank hint. Manifest-file matches
//! score 1.0; framework deps inferred from `package.json` score 0.8 (could
//! be a transitive or unused dep); ecosystem fallbacks score 0.4.
// Module not yet wired into main; integration lands with `gng skill recommend`.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StackTag {
    pub name: String,
    pub ecosystem: String,
    /// 0.0..=1.0. Higher = stronger signal. Manifest hit = 1.0, dep hint = 0.8.
    pub confidence_bp: u16,
}

impl StackTag {
    fn new(name: &str, ecosystem: &str, confidence: f32) -> Self {
        let cb = (confidence.clamp(0.0, 1.0) * 10_000.0).round() as u16;
        Self {
            name: name.to_string(),
            ecosystem: ecosystem.to_string(),
            confidence_bp: cb,
        }
    }
    pub fn confidence(&self) -> f32 {
        self.confidence_bp as f32 / 10_000.0
    }
}

/// Inspect a directory and return the stack tags it advertises. Missing
/// path returns empty — callers shouldn't have to special-case "no repo".
pub fn detect(root: &Path) -> Vec<StackTag> {
    let mut tags: BTreeSet<StackTag> = BTreeSet::new();

    if root.join("Cargo.toml").exists() {
        tags.insert(StackTag::new("rust", "rust", 1.0));
    }
    if root.join("go.mod").exists() {
        tags.insert(StackTag::new("go", "go", 1.0));
    }
    if root.join("pyproject.toml").exists() || root.join("requirements.txt").exists() {
        tags.insert(StackTag::new("python", "python", 1.0));
    }
    if root.join("pubspec.yaml").exists() {
        tags.insert(StackTag::new("flutter", "dart", 1.0));
    }
    if root.join("Gemfile").exists() {
        tags.insert(StackTag::new("ruby", "ruby", 1.0));
    }

    if let Ok(pkg) = std::fs::read_to_string(root.join("package.json")) {
        tags.insert(StackTag::new("node", "node", 1.0));
        for (dep, label) in framework_hints(&pkg) {
            tags.insert(StackTag::new(dep, "node", 0.8));
            // label kept around so future versions can record the matched
            // dep name when it differs from the framework tag.
            let _ = label;
        }
    }

    if root.join("Dockerfile").exists() {
        tags.insert(StackTag::new("docker", "infra", 0.4));
    }

    tags.into_iter().collect()
}

/// Parse `package.json` (minimally — we don't need full schema) and pull
/// out the frameworks we care about. Returns `(stack_tag, source_label)`.
fn framework_hints(pkg_json: &str) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    // Crude but durable: we look for `"<name>":` inside the dependencies
    // and devDependencies object literals. We avoid pulling in serde_json
    // here so this stays a leaf module with zero new deps.
    let has = |needle: &str| -> bool {
        let key = format!("\"{}\"", needle);
        // skip self-referential `"name": "<needle>"` matches at root
        // by only counting occurrences AFTER a `dependencies` section header.
        match pkg_json.find("dependencies") {
            Some(idx) => pkg_json[idx..].contains(&key),
            None => false,
        }
    };
    for (dep, framework) in [
        ("astro", "astro"),
        ("next", "next"),
        ("nuxt", "nuxt"),
        ("@remix-run/react", "remix"),
        ("@sveltejs/kit", "sveltekit"),
        ("svelte", "svelte"),
        ("vue", "vue"),
        ("react", "react"),
        ("solid-js", "solid"),
        ("hono", "hono"),
        ("express", "express"),
        ("fastify", "fastify"),
        ("vite", "vite"),
        ("tailwindcss", "tailwind"),
    ] {
        if has(dep) {
            out.push((framework, dep));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn touch(dir: &Path, name: &str, body: &str) {
        std::fs::write(dir.join(name), body).unwrap();
    }

    #[test]
    fn detects_rust_from_cargo_toml() {
        let d = tempdir().unwrap();
        touch(
            d.path(),
            "Cargo.toml",
            "[package]\nname=\"x\"\nversion=\"0\"\n",
        );
        let tags = detect(d.path());
        assert!(
            tags.iter()
                .any(|t| t.name == "rust" && t.ecosystem == "rust")
        );
    }

    #[test]
    fn detects_node_plus_astro_from_package_json() {
        let d = tempdir().unwrap();
        touch(
            d.path(),
            "package.json",
            r#"{
              "name": "site",
              "dependencies": { "astro": "^4.0", "@astrojs/tailwind": "^5", "tailwindcss": "^3" }
            }"#,
        );
        let tags = detect(d.path());
        let names: Vec<&str> = tags.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"node"));
        assert!(names.contains(&"astro"));
        assert!(names.contains(&"tailwind"));
        // confidence: framework deps get 0.8, manifest base gets 1.0
        let astro = tags.iter().find(|t| t.name == "astro").unwrap();
        assert!((astro.confidence() - 0.8).abs() < 0.0001);
        let node = tags.iter().find(|t| t.name == "node").unwrap();
        assert!((node.confidence() - 1.0).abs() < 0.0001);
    }

    #[test]
    fn does_not_falsely_match_name_field() {
        // The repo's package.json has `"name":"react"` — must not count
        // that as a `react` dep. Only matches under a dependencies block.
        let d = tempdir().unwrap();
        touch(
            d.path(),
            "package.json",
            r#"{"name":"react","version":"1.0.0"}"#,
        );
        let tags = detect(d.path());
        assert!(tags.iter().any(|t| t.name == "node"));
        assert!(!tags.iter().any(|t| t.name == "react"));
    }

    #[test]
    fn empty_dir_returns_empty() {
        let d = tempdir().unwrap();
        let tags = detect(d.path());
        assert!(tags.is_empty(), "expected empty, got {tags:?}");
    }

    #[test]
    fn multi_ecosystem_repo_yields_multiple_tags() {
        // A Rust + Python repo (e.g. ML pipeline with a Rust extension)
        // should surface both ecosystems.
        let d = tempdir().unwrap();
        touch(
            d.path(),
            "Cargo.toml",
            "[package]\nname=\"x\"\nversion=\"0\"\n",
        );
        touch(d.path(), "pyproject.toml", "[project]\nname=\"x\"\n");
        let tags = detect(d.path());
        let ecosystems: Vec<&str> = tags.iter().map(|t| t.ecosystem.as_str()).collect();
        assert!(ecosystems.contains(&"rust"));
        assert!(ecosystems.contains(&"python"));
    }
}
