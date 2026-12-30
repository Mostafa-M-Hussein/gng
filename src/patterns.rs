//! Pattern detector: scans the codebase and extracts real project patterns
//! (framework, styling, state management, UI library, i18n, testing, naming, etc.)
//!
//! Detected patterns are stored as KNOWLEDGE nodes in the project graph
//! with tag="pattern" and scope tags (frontend/backend/testing/etc.).
//! They auto-surface in code_context/code_related when working on linked code.
//!
//! This replaces the need for hand-written CLAUDE.md pattern rules —
//! the graph knows the patterns and serves only the relevant ones per task.

use std::collections::HashMap;
use std::path::Path;

/// A detected project pattern
#[derive(Debug, Clone)]
pub struct DetectedPattern {
    /// Scope category: frontend, backend, testing, infra, naming, i18n
    pub scope: String,
    /// Subject key: e.g. "frontend/styling", "backend/orm", "testing/unit"
    pub subject: String,
    /// Human-readable rule to enforce
    pub rule: String,
    /// Code symbols this pattern is linked to (for graph edges)
    pub links: Vec<String>,
    /// Evidence: files/imports that prove this pattern
    #[allow(dead_code)]
    // Written during detection; available for callers that display diagnostics.
    pub evidence: Vec<String>,
}

/// Scan a project directory and detect patterns from files + content
pub fn detect_patterns(
    project_root: &Path,
    file_list: &[(String, String)],
) -> Vec<DetectedPattern> {
    let mut patterns = Vec::new();

    // Build lookup maps
    let mut extensions: HashMap<String, usize> = HashMap::new();
    let mut import_counts: HashMap<String, usize> = HashMap::new();
    let mut dir_structure: Vec<String> = Vec::new();
    let mut has_file: HashMap<String, bool> = HashMap::new();

    for (path, _node_type) in file_list {
        // Count extensions
        if let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) {
            *extensions.entry(ext.to_string()).or_default() += 1;
        }

        // Track directory structure
        if let Some(parent) = Path::new(path).parent().and_then(|p| p.to_str()) {
            dir_structure.push(parent.to_string());
        }

        // Track specific files
        let filename = Path::new(path)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("");
        has_file.insert(filename.to_lowercase(), true);
        has_file.insert(path.to_lowercase(), true);
    }

    // Scan actual file contents for imports/patterns
    for (path, _) in file_list {
        let full_path = project_root.join(path.trim_start_matches("./"));
        if let Ok(content) = std::fs::read_to_string(&full_path) {
            // Only scan first 50 lines for imports (fast)
            for line in content.lines().take(50) {
                let line = line.trim();
                // JS/TS imports
                if line.starts_with("import ") || line.starts_with("from ") {
                    for pkg in extract_import_packages(line) {
                        *import_counts.entry(pkg).or_default() += 1;
                    }
                }
                // Python imports
                if line.starts_with("from ") || (line.starts_with("import ") && !line.contains('{'))
                {
                    for pkg in extract_python_imports(line) {
                        *import_counts.entry(pkg).or_default() += 1;
                    }
                }
                // Rust use statements
                if line.starts_with("use ") {
                    for pkg in extract_rust_uses(line) {
                        *import_counts.entry(pkg).or_default() += 1;
                    }
                }
            }

            // Check for Tailwind usage (className with Tailwind patterns)
            if content.contains("className")
                && (content.contains("flex ")
                    || content.contains("bg-")
                    || content.contains("text-"))
            {
                *import_counts.entry("tailwind".to_string()).or_default() += 1;
            }
        }
    }

    // === DETECT FRAMEWORK ===
    detect_framework(&import_counts, &has_file, &extensions, &mut patterns);

    // === DETECT STYLING ===
    detect_styling(&import_counts, &has_file, &mut patterns);

    // === DETECT UI LIBRARY ===
    detect_ui_library(&import_counts, &has_file, &dir_structure, &mut patterns);

    // === DETECT STATE MANAGEMENT ===
    detect_state(&import_counts, &mut patterns);

    // === DETECT I18N ===
    detect_i18n(&import_counts, &has_file, &mut patterns);

    // === DETECT TESTING ===
    detect_testing(&import_counts, &has_file, &extensions, &mut patterns);

    // === DETECT ORM / DATABASE ===
    detect_database(&import_counts, &has_file, &mut patterns);

    // === DETECT NAMING CONVENTION ===
    detect_naming(file_list, &mut patterns);

    // === DETECT DIRECTORY STRUCTURE ===
    detect_directory_structure(&dir_structure, &mut patterns);

    patterns
}

fn extract_import_packages(line: &str) -> Vec<String> {
    // Extract package names from: import X from 'pkg' / import { X } from 'pkg'
    let mut pkgs = Vec::new();
    if let Some(from_idx) = line.find("from ") {
        let rest = &line[from_idx + 5..];
        let pkg = rest
            .trim()
            .trim_matches(|c| c == '\'' || c == '"' || c == ';');
        if !pkg.starts_with('.') && !pkg.starts_with('/') {
            // External package
            let root = pkg.split('/').next().unwrap_or(pkg);
            let root = if root.starts_with('@') {
                // Scoped package: @org/pkg
                pkg.splitn(3, '/').take(2).collect::<Vec<_>>().join("/")
            } else {
                root.to_string()
            };
            pkgs.push(root);
        }
    }
    pkgs
}

fn extract_python_imports(line: &str) -> Vec<String> {
    let mut pkgs = Vec::new();
    let line = line.trim();
    if line.starts_with("from ") {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            let pkg = parts[1].split('.').next().unwrap_or(parts[1]);
            pkgs.push(pkg.to_string());
        }
    } else if line.starts_with("import ") {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            let pkg = parts[1].split('.').next().unwrap_or(parts[1]);
            pkgs.push(pkg.to_string());
        }
    }
    pkgs
}

fn extract_rust_uses(line: &str) -> Vec<String> {
    let mut pkgs = Vec::new();
    let line = line.trim().trim_start_matches("use ").trim_end_matches(';');
    let root = line.split("::").next().unwrap_or(line);
    if root != "std"
        && root != "core"
        && root != "alloc"
        && root != "crate"
        && root != "super"
        && root != "self"
    {
        pkgs.push(root.to_string());
    }
    pkgs
}

fn detect_framework(
    imports: &HashMap<String, usize>,
    files: &HashMap<String, bool>,
    exts: &HashMap<String, usize>,
    out: &mut Vec<DetectedPattern>,
) {
    // Next.js
    if imports.contains_key("next")
        || files.contains_key("next.config.js")
        || files.contains_key("next.config.mjs")
        || files.contains_key("next.config.ts")
    {
        let is_app_router = files
            .keys()
            .any(|f| f.contains("app/") && (f.contains("page.tsx") || f.contains("layout.tsx")));
        let router = if is_app_router {
            "App Router"
        } else {
            "Pages Router"
        };
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/framework".into(),
            rule: format!("Next.js with {}. Follow Next.js conventions: use server components by default, 'use client' only when needed. File-based routing.", router),
            links: vec![],
            evidence: vec!["next.config.*".into()],
        });
    }
    // React (without Next)
    else if imports.contains_key("react") && !imports.contains_key("next") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/framework".into(),
            rule: "React (standalone, no framework). Use functional components with hooks.".into(),
            links: vec![],
            evidence: vec!["react imports".into()],
        });
    }
    // Vue
    if imports.contains_key("vue") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/framework".into(),
            rule: "Vue.js. Use Composition API with <script setup>. No Options API.".into(),
            links: vec![],
            evidence: vec!["vue imports".into()],
        });
    }
    // Express / NestJS / Fastify
    if imports.contains_key("express") {
        out.push(DetectedPattern {
            scope: "backend".into(),
            subject: "backend/framework".into(),
            rule: "Express.js backend. Use middleware pattern. Validate inputs with middleware."
                .into(),
            links: vec![],
            evidence: vec!["express imports".into()],
        });
    }
    if imports.contains_key("@nestjs/common") || imports.contains_key("@nestjs/core") {
        out.push(DetectedPattern {
            scope: "backend".into(),
            subject: "backend/framework".into(),
            rule: "NestJS backend. Use decorators (@Controller, @Injectable, @Get). Follow module/service/controller structure.".into(),
            links: vec![],
            evidence: vec!["@nestjs imports".into()],
        });
    }
    // Rust project
    if *exts.get("rs").unwrap_or(&0) > 0 {
        if imports.contains_key("axum") {
            out.push(DetectedPattern {
                scope: "backend".into(),
                subject: "backend/framework".into(),
                rule: "Rust + Axum web framework. Use extractors for request parsing. Tower middleware for shared logic.".into(),
                links: vec![],
                evidence: vec!["axum imports".into()],
            });
        }
        if imports.contains_key("tokio") {
            out.push(DetectedPattern {
                scope: "backend".into(),
                subject: "backend/async".into(),
                rule: "Tokio async runtime. Use async/await throughout. Avoid blocking calls in async context.".into(),
                links: vec![],
                evidence: vec!["tokio imports".into()],
            });
        }
    }
    // Python project
    if *exts.get("py").unwrap_or(&0) > 0 {
        if imports.contains_key("fastapi") {
            out.push(DetectedPattern {
                scope: "backend".into(),
                subject: "backend/framework".into(),
                rule: "FastAPI backend. Use Pydantic models for request/response. Type hints required.".into(),
                links: vec![],
                evidence: vec!["fastapi imports".into()],
            });
        }
        if imports.contains_key("django") {
            out.push(DetectedPattern {
                scope: "backend".into(),
                subject: "backend/framework".into(),
                rule: "Django backend. Follow MVT pattern. Use Django ORM, not raw SQL.".into(),
                links: vec![],
                evidence: vec!["django imports".into()],
            });
        }
    }
}

fn detect_styling(
    imports: &HashMap<String, usize>,
    files: &HashMap<String, bool>,
    out: &mut Vec<DetectedPattern>,
) {
    let tailwind_count = *imports.get("tailwind").unwrap_or(&0);
    let has_tailwind_config = files.contains_key("tailwind.config.js")
        || files.contains_key("tailwind.config.ts")
        || files.contains_key("tailwind.config.mjs");

    if tailwind_count > 0 || has_tailwind_config {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/styling".into(),
            rule: "Tailwind CSS ONLY. Use the project's design tokens from tailwind.config. Do NOT invent new colors — use only existing tokens (primary, secondary, muted, destructive, etc.). No CSS modules. No styled-components. No inline style={{}}. Use cn() utility for conditional classes.".into(),
            links: vec![],
            evidence: vec![format!("{} files use Tailwind classes", tailwind_count)],
        });
    }
    if imports.contains_key("styled-components") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/styling".into(),
            rule: "styled-components. Use the theme object for colors/spacing. No raw CSS values."
                .into(),
            links: vec![],
            evidence: vec!["styled-components imports".into()],
        });
    }
}

fn detect_ui_library(
    imports: &HashMap<String, usize>,
    _files: &HashMap<String, bool>,
    dirs: &[String],
    out: &mut Vec<DetectedPattern>,
) {
    // shadcn/ui detection: components/ui/ directory with specific files
    let has_ui_dir = dirs.iter().any(|d| d.contains("components/ui"));
    let has_shadcn_imports = imports.contains_key("@radix-ui")
        || imports.contains_key("class-variance-authority")
        || imports.contains_key("cmdk");

    if has_ui_dir || has_shadcn_imports {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/ui-library".into(),
            rule: "shadcn/ui components in components/ui/. Check what exists BEFORE creating new components. Use the existing Button, Card, Dialog, Input, etc. No custom component wrappers unless the pattern appears 3+ times.".into(),
            links: vec![],
            evidence: vec!["components/ui/ directory".into()],
        });
    }
    if imports.contains_key("@mui/material") || imports.contains_key("@material-ui/core") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/ui-library".into(),
            rule: "Material UI. Use MUI components. Follow MUI theming system. No mixing with other UI libraries.".into(),
            links: vec![],
            evidence: vec!["@mui imports".into()],
        });
    }
    if imports.contains_key("@chakra-ui/react") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/ui-library".into(),
            rule: "Chakra UI. Use Chakra components and theme tokens. No raw CSS alongside Chakra."
                .into(),
            links: vec![],
            evidence: vec!["@chakra-ui imports".into()],
        });
    }
}

fn detect_state(imports: &HashMap<String, usize>, out: &mut Vec<DetectedPattern>) {
    if imports.contains_key("zustand") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/state".into(),
            rule: "Zustand for global state. Create stores in dedicated files (e.g., stores/auth.ts). No Redux. No Context API for state management.".into(),
            links: vec![],
            evidence: vec!["zustand imports".into()],
        });
    }
    if imports.contains_key("redux") || imports.contains_key("@reduxjs/toolkit") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/state".into(),
            rule: "Redux Toolkit for state. Use createSlice + createAsyncThunk. No legacy Redux patterns.".into(),
            links: vec![],
            evidence: vec!["redux imports".into()],
        });
    }
    if imports.contains_key("@tanstack/react-query") || imports.contains_key("react-query") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/data-fetching".into(),
            rule: "React Query (TanStack Query) for server state. Use useQuery/useMutation hooks. Never useEffect+fetch for data loading. Invalidate queries after mutations.".into(),
            links: vec![],
            evidence: vec!["react-query imports".into()],
        });
    }
    if imports.contains_key("swr") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/data-fetching".into(),
            rule: "SWR for data fetching. Use useSWR hooks. No useEffect+fetch.".into(),
            links: vec![],
            evidence: vec!["swr imports".into()],
        });
    }
}

fn detect_i18n(
    imports: &HashMap<String, usize>,
    files: &HashMap<String, bool>,
    out: &mut Vec<DetectedPattern>,
) {
    if imports.contains_key("next-intl") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/i18n".into(),
            rule: "next-intl for i18n. Use useTranslations() hook. NEVER hardcode user-facing strings. Add keys to ALL locale files (messages/*.json). Arabic-first if RTL market.".into(),
            links: vec![],
            evidence: vec!["next-intl imports".into()],
        });
    }
    if imports.contains_key("react-i18next") || imports.contains_key("i18next") {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/i18n".into(),
            rule: "react-i18next for i18n. Use useTranslation() hook. Never hardcode strings. Add keys to all locale files.".into(),
            links: vec![],
            evidence: vec!["i18next imports".into()],
        });
    }
    // Check for locale files
    let has_locale_files = files
        .keys()
        .any(|f| f.contains("messages/") || f.contains("locales/") || f.contains("i18n/"));
    if has_locale_files {
        out.push(DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/locales".into(),
            rule: "Locale files detected. When adding user-facing text, add translation keys to ALL locale files, not just one language.".into(),
            links: vec![],
            evidence: vec!["messages/ or locales/ directory".into()],
        });
    }
}

fn detect_testing(
    imports: &HashMap<String, usize>,
    files: &HashMap<String, bool>,
    exts: &HashMap<String, usize>,
    out: &mut Vec<DetectedPattern>,
) {
    if imports.contains_key("vitest")
        || files.contains_key("vitest.config.ts")
        || files.contains_key("vitest.config.js")
    {
        out.push(DetectedPattern {
            scope: "testing".into(),
            subject: "testing/unit".into(),
            rule: "Vitest for unit tests. Use describe/it/expect pattern. Mock external deps with vi.mock(). Co-locate tests with source (file.test.ts next to file.ts).".into(),
            links: vec![],
            evidence: vec!["vitest config/imports".into()],
        });
    }
    if imports.contains_key("jest")
        || files.contains_key("jest.config.ts")
        || files.contains_key("jest.config.js")
    {
        out.push(DetectedPattern {
            scope: "testing".into(),
            subject: "testing/unit".into(),
            rule: "Jest for unit tests. Use describe/it/expect pattern. Mock with jest.mock()."
                .into(),
            links: vec![],
            evidence: vec!["jest config/imports".into()],
        });
    }
    if imports.contains_key("@playwright/test") || files.contains_key("playwright.config.ts") {
        out.push(DetectedPattern {
            scope: "testing".into(),
            subject: "testing/e2e".into(),
            rule: "Playwright for E2E tests. Tests in e2e/ directory. Use page.goto + locators. No hardcoded waits — use waitForSelector.".into(),
            links: vec![],
            evidence: vec!["playwright config/imports".into()],
        });
    }
    // Rust tests
    if *exts.get("rs").unwrap_or(&0) > 0 {
        out.push(DetectedPattern {
            scope: "testing".into(),
            subject: "testing/rust".into(),
            rule: "Rust #[test] and #[tokio::test] for unit tests. Tests in same file as code (mod tests {}). Use assert_eq!/assert! macros. Run with cargo test.".into(),
            links: vec![],
            evidence: vec!["Rust source files".into()],
        });
    }
}

fn detect_database(
    imports: &HashMap<String, usize>,
    files: &HashMap<String, bool>,
    out: &mut Vec<DetectedPattern>,
) {
    if imports.contains_key("drizzle-orm") {
        out.push(DetectedPattern {
            scope: "backend".into(),
            subject: "backend/orm".into(),
            rule: "Drizzle ORM for database. Define schemas in schema.ts files. Use Drizzle query builder — no raw SQL unless absolutely necessary. Run migrations with drizzle-kit.".into(),
            links: vec![],
            evidence: vec!["drizzle-orm imports".into()],
        });
    }
    if imports.contains_key("@prisma/client") || files.contains_key("prisma/schema.prisma") {
        out.push(DetectedPattern {
            scope: "backend".into(),
            subject: "backend/orm".into(),
            rule: "Prisma ORM. Schema in prisma/schema.prisma. Use Prisma Client for queries. Run prisma migrate for schema changes. Never modify the generated client.".into(),
            links: vec![],
            evidence: vec!["prisma config/imports".into()],
        });
    }
    if imports.contains_key("typeorm") {
        out.push(DetectedPattern {
            scope: "backend".into(),
            subject: "backend/orm".into(),
            rule: "TypeORM for database. Use decorators (@Entity, @Column). Repository pattern for queries.".into(),
            links: vec![],
            evidence: vec!["typeorm imports".into()],
        });
    }
}

fn detect_naming(file_list: &[(String, String)], out: &mut Vec<DetectedPattern>) {
    let mut kebab = 0;
    let mut camel = 0;
    let mut pascal = 0;
    let mut snake = 0;

    for (path, _) in file_list {
        let filename = Path::new(path)
            .file_stem()
            .and_then(|f| f.to_str())
            .unwrap_or("");
        if filename.is_empty() || filename.starts_with('.') {
            continue;
        }
        if filename.contains('-') {
            kebab += 1;
        } else if filename.contains('_') {
            snake += 1;
        } else if filename
            .chars()
            .next()
            .map(|c| c.is_uppercase())
            .unwrap_or(false)
        {
            pascal += 1;
        } else {
            camel += 1;
        }
    }

    let total = kebab + camel + pascal + snake;
    if total == 0 {
        return;
    }

    let dominant = if kebab >= camel && kebab >= pascal && kebab >= snake {
        ("kebab-case", kebab)
    } else if snake >= camel && snake >= pascal {
        ("snake_case", snake)
    } else if pascal >= camel {
        ("PascalCase", pascal)
    } else {
        ("camelCase", camel)
    };

    let pct = (dominant.1 as f64 / total as f64 * 100.0) as u32;
    if pct > 40 {
        out.push(DetectedPattern {
            scope: "naming".into(),
            subject: "naming/files".into(),
            rule: format!(
                "File naming: {} ({}% of {} files). Follow this convention for new files.",
                dominant.0, pct, total
            ),
            links: vec![],
            evidence: vec![format!(
                "{}: {}, snake: {}, pascal: {}, camel: {}",
                dominant.0, dominant.1, snake, pascal, camel
            )],
        });
    }
}

fn detect_directory_structure(dirs: &[String], out: &mut Vec<DetectedPattern>) {
    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    for dir in dirs {
        let top = dir.split('/').take(3).collect::<Vec<_>>().join("/");
        *dir_counts.entry(top).or_default() += 1;
    }

    // Detect feature-based vs type-based structure
    let feature_dirs = ["features/", "modules/", "domains/"];
    let type_dirs = ["components/", "hooks/", "services/", "utils/", "types/"];

    let is_feature_based = dirs
        .iter()
        .any(|d| feature_dirs.iter().any(|f| d.contains(f)));
    let is_type_based = dirs.iter().any(|d| type_dirs.iter().any(|f| d.contains(f)));

    if is_feature_based {
        out.push(DetectedPattern {
            scope: "structure".into(),
            subject: "structure/organization".into(),
            rule: "Feature-based directory structure. Group by feature/domain, not by type. Each feature has its own components, hooks, and utils.".into(),
            links: vec![],
            evidence: vec!["features/ or modules/ directory detected".into()],
        });
    } else if is_type_based {
        out.push(DetectedPattern {
            scope: "structure".into(),
            subject: "structure/organization".into(),
            rule: "Type-based directory structure: components/, hooks/, services/, utils/, types/. Follow this organization for new files.".into(),
            links: vec![],
            evidence: vec!["components/ or services/ directories detected".into()],
        });
    }
}

/// Format detected patterns as a CLAUDE.md section
pub fn format_as_claudemd(patterns: &[DetectedPattern]) -> String {
    if patterns.is_empty() {
        return "No patterns detected.\n".into();
    }

    let mut out = String::new();
    out.push_str("## AUTO-DETECTED PROJECT PATTERNS\n\n");
    out.push_str(
        "These rules were auto-generated by `gng patterns` from scanning the actual codebase.\n",
    );
    out.push_str("Claude MUST follow them. Re-run `gng patterns --write` to refresh after major refactors.\n\n");

    // Group by scope
    let mut by_scope: HashMap<String, Vec<&DetectedPattern>> = HashMap::new();
    for p in patterns {
        by_scope.entry(p.scope.clone()).or_default().push(p);
    }

    let scope_order = [
        "frontend",
        "backend",
        "testing",
        "naming",
        "structure",
        "infra",
    ];
    for scope in &scope_order {
        if let Some(pats) = by_scope.get(*scope) {
            out.push_str(&format!("### {}\n", scope.to_uppercase()));
            for p in pats {
                out.push_str(&format!("- **{}**: {}\n", p.subject, p.rule));
            }
            out.push('\n');
        }
    }

    // Any scopes not in the order
    for (scope, pats) in &by_scope {
        if !scope_order.contains(&scope.as_str()) {
            out.push_str(&format!("### {}\n", scope.to_uppercase()));
            for p in pats {
                out.push_str(&format!("- **{}**: {}\n", p.subject, p.rule));
            }
            out.push('\n');
        }
    }

    out
}

/// Format detected patterns as a compact response for the MCP tool
pub fn format_for_scope(patterns: &[DetectedPattern], scope: &str) -> String {
    let filtered: Vec<&DetectedPattern> = if scope == "all" {
        patterns.iter().collect()
    } else {
        patterns.iter().filter(|p| p.scope == scope).collect()
    };

    if filtered.is_empty() {
        return format!("No patterns detected for scope '{}'.\n", scope);
    }

    let mut out = format!("=== Project Rules ({}) ===\n\n", scope);
    for p in &filtered {
        out.push_str(&format!("[{}] {}\n", p.subject, p.rule));
    }
    out.push_str(&format!("\n{} rules total.\n", filtered.len()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    // ── extract_import_packages ───────────────────────────────────────────────

    #[test]
    fn extract_import_packages_named_import() {
        let pkgs = extract_import_packages("import { useState } from 'react'");
        assert_eq!(pkgs, vec!["react"]);
    }

    #[test]
    fn extract_import_packages_default_import() {
        let pkgs = extract_import_packages("import Router from 'next/router'");
        assert_eq!(pkgs, vec!["next"]);
    }

    #[test]
    fn extract_import_packages_scoped_package() {
        let pkgs = extract_import_packages("import { Button } from '@radix-ui/react-button'");
        assert_eq!(pkgs, vec!["@radix-ui/react-button"]);
    }

    #[test]
    fn extract_import_packages_ignores_relative_imports() {
        let pkgs = extract_import_packages("import { foo } from './utils'");
        assert!(pkgs.is_empty());
    }

    #[test]
    fn extract_import_packages_ignores_absolute_path() {
        let pkgs = extract_import_packages("import cfg from '/config'");
        assert!(pkgs.is_empty());
    }

    #[test]
    fn extract_import_packages_no_from_returns_empty() {
        let pkgs = extract_import_packages("const x = 1;");
        assert!(pkgs.is_empty());
    }

    // ── extract_python_imports ────────────────────────────────────────────────

    #[test]
    fn extract_python_imports_from_style() {
        let pkgs = extract_python_imports("from fastapi import FastAPI");
        assert_eq!(pkgs, vec!["fastapi"]);
    }

    #[test]
    fn extract_python_imports_import_style() {
        let pkgs = extract_python_imports("import numpy");
        assert_eq!(pkgs, vec!["numpy"]);
    }

    #[test]
    fn extract_python_imports_submodule_stripped() {
        let pkgs = extract_python_imports("from sklearn.linear_model import LinearRegression");
        assert_eq!(pkgs, vec!["sklearn"]);
    }

    #[test]
    fn extract_python_imports_empty_line() {
        let pkgs = extract_python_imports("");
        assert!(pkgs.is_empty());
    }

    // ── extract_rust_uses ─────────────────────────────────────────────────────

    #[test]
    fn extract_rust_uses_external_crate() {
        let pkgs = extract_rust_uses("use serde_json::Value;");
        assert_eq!(pkgs, vec!["serde_json"]);
    }

    #[test]
    fn extract_rust_uses_ignores_std() {
        let pkgs = extract_rust_uses("use std::collections::HashMap;");
        assert!(pkgs.is_empty());
    }

    #[test]
    fn extract_rust_uses_ignores_crate_self_super() {
        for prefix in ["use crate::foo;", "use self::bar;", "use super::baz;"] {
            assert!(
                extract_rust_uses(prefix).is_empty(),
                "should ignore: {}",
                prefix
            );
        }
    }

    #[test]
    fn extract_rust_uses_tokio() {
        let pkgs = extract_rust_uses("use tokio::runtime::Handle;");
        assert_eq!(pkgs, vec!["tokio"]);
    }

    // ── format_as_claudemd ────────────────────────────────────────────────────

    #[test]
    fn format_as_claudemd_empty_patterns() {
        let out = format_as_claudemd(&[]);
        assert_eq!(out, "No patterns detected.\n");
    }

    #[test]
    fn format_as_claudemd_includes_header() {
        let p = DetectedPattern {
            scope: "frontend".into(),
            subject: "frontend/framework".into(),
            rule: "Use React hooks.".into(),
            links: vec![],
            evidence: vec![],
        };
        let out = format_as_claudemd(&[p]);
        assert!(out.contains("AUTO-DETECTED PROJECT PATTERNS"), "{}", out);
        assert!(out.contains("FRONTEND"), "{}", out);
        assert!(out.contains("Use React hooks"), "{}", out);
    }

    #[test]
    fn format_as_claudemd_groups_by_scope() {
        let patterns = vec![
            DetectedPattern {
                scope: "backend".into(),
                subject: "backend/orm".into(),
                rule: "Use Drizzle.".into(),
                links: vec![],
                evidence: vec![],
            },
            DetectedPattern {
                scope: "frontend".into(),
                subject: "frontend/ui".into(),
                rule: "Use Shadcn.".into(),
                links: vec![],
                evidence: vec![],
            },
        ];
        let out = format_as_claudemd(&patterns);
        assert!(out.contains("FRONTEND"), "{}", out);
        assert!(out.contains("BACKEND"), "{}", out);
    }

    // ── format_for_scope ──────────────────────────────────────────────────────

    #[test]
    fn format_for_scope_no_match_returns_no_rules_message() {
        let p = DetectedPattern {
            scope: "backend".into(),
            subject: "s".into(),
            rule: "r".into(),
            links: vec![],
            evidence: vec![],
        };
        let out = format_for_scope(&[p], "frontend");
        assert!(out.contains("No") || out.contains("frontend"), "{}", out);
    }

    #[test]
    fn format_for_scope_all_returns_all_patterns() {
        let patterns = vec![
            DetectedPattern {
                scope: "frontend".into(),
                subject: "f".into(),
                rule: "r1".into(),
                links: vec![],
                evidence: vec![],
            },
            DetectedPattern {
                scope: "backend".into(),
                subject: "b".into(),
                rule: "r2".into(),
                links: vec![],
                evidence: vec![],
            },
        ];
        let out = format_for_scope(&patterns, "all");
        assert!(out.contains("r1") && out.contains("r2"), "{}", out);
    }

    #[test]
    fn format_for_scope_filters_to_requested_scope() {
        let patterns = vec![
            DetectedPattern {
                scope: "frontend".into(),
                subject: "f".into(),
                rule: "fe-rule".into(),
                links: vec![],
                evidence: vec![],
            },
            DetectedPattern {
                scope: "backend".into(),
                subject: "b".into(),
                rule: "be-rule".into(),
                links: vec![],
                evidence: vec![],
            },
        ];
        let out = format_for_scope(&patterns, "frontend");
        assert!(out.contains("fe-rule"), "{}", out);
        assert!(!out.contains("be-rule"), "{}", out);
    }

    // ── detect_patterns ───────────────────────────────────────────────────────

    #[test]
    fn detect_patterns_empty_file_list_returns_empty() {
        let patterns = detect_patterns(Path::new("/tmp"), &[]);
        assert!(patterns.is_empty());
    }
}
