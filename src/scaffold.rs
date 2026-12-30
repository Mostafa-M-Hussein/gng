//! Ships gng's Claude Code skills + slash commands into a project's `.claude/`.
//! Files are authored under `assets/claude/`, embedded via `include_str!`, and
//! written project-locally only — never into any global config.

use std::path::Path;

#[derive(Debug, PartialEq)]
pub enum AssetStatus {
    Created(String),
    Refreshed(String),
    AlreadyPresent(String),
    Failed(String, String),
}

/// (path relative to `<project>/.claude/`, file contents). Source of truth for
/// every skill/command gng ships. Add one line per new asset file.
impl AssetStatus {
    /// The asset's path relative to `<project>/.claude/` (e.g. `commands/impact.md`).
    pub fn rel_path(&self) -> &str {
        match self {
            AssetStatus::Created(p)
            | AssetStatus::Refreshed(p)
            | AssetStatus::AlreadyPresent(p) => p,
            AssetStatus::Failed(p, _) => p,
        }
    }
}

pub const CLAUDE_ASSETS: &[(&str, &str)] = &[
    (
        "commands/impact.md",
        include_str!("../assets/claude/commands/impact.md"),
    ),
    (
        "commands/squad.md",
        include_str!("../assets/claude/commands/squad.md"),
    ),
    (
        "commands/gg.md",
        include_str!("../assets/claude/commands/gg.md"),
    ),
    (
        "commands/reshape.md",
        include_str!("../assets/claude/commands/reshape.md"),
    ),
    (
        "commands/breaking.md",
        include_str!("../assets/claude/commands/breaking.md"),
    ),
    (
        "commands/route.md",
        include_str!("../assets/claude/commands/route.md"),
    ),
    (
        "commands/schema.md",
        include_str!("../assets/claude/commands/schema.md"),
    ),
    (
        "skills/impact/SKILL.md",
        include_str!("../assets/claude/skills/impact/SKILL.md"),
    ),
    (
        "skills/squad/SKILL.md",
        include_str!("../assets/claude/skills/squad/SKILL.md"),
    ),
    (
        "skills/gotchas/SKILL.md",
        include_str!("../assets/claude/skills/gotchas/SKILL.md"),
    ),
];

/// Write the embedded skills/commands into `<project_dir>/.claude/`.
/// `force` overwrites existing files; otherwise write-if-missing.
pub fn write_claude_assets(project_dir: &Path, force: bool) -> Vec<AssetStatus> {
    write_assets(project_dir, force, CLAUDE_ASSETS)
}

fn write_assets(project_dir: &Path, force: bool, manifest: &[(&str, &str)]) -> Vec<AssetStatus> {
    let claude = project_dir.join(".claude");
    let mut out = Vec::with_capacity(manifest.len());
    for (rel, contents) in manifest {
        if rel.contains("..") || rel.starts_with('/') {
            out.push(AssetStatus::Failed(
                rel.to_string(),
                "invalid asset path".into(),
            ));
            continue;
        }
        let dest = claude.join(rel);
        let existed = dest.exists();
        if existed && !force {
            out.push(AssetStatus::AlreadyPresent(rel.to_string()));
            continue;
        }
        if let Some(parent) = dest.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            out.push(AssetStatus::Failed(rel.to_string(), e.to_string()));
            continue;
        }
        match std::fs::write(&dest, contents) {
            Ok(_) if existed => out.push(AssetStatus::Refreshed(rel.to_string())),
            Ok(_) => out.push(AssetStatus::Created(rel.to_string())),
            Err(e) => out.push(AssetStatus::Failed(rel.to_string(), e.to_string())),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);
    fn tmp() -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("scaffold-{}-{n}", std::process::id()))
    }
    const M: &[(&str, &str)] = &[("commands/x.md", "hello"), ("skills/y/SKILL.md", "world")];

    #[test]
    fn creates_missing_files_with_dirs() {
        let p = tmp();
        let out = write_assets(&p, false, M);
        assert!(matches!(out[0], AssetStatus::Created(_)));
        assert_eq!(
            std::fs::read_to_string(p.join(".claude/commands/x.md")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(p.join(".claude/skills/y/SKILL.md")).unwrap(),
            "world"
        );
        let _ = std::fs::remove_dir_all(&p);
    }

    #[test]
    fn skips_existing_without_force() {
        let p = tmp();
        write_assets(&p, false, M);
        std::fs::write(p.join(".claude/commands/x.md"), "EDITED").unwrap();
        let out = write_assets(&p, false, M);
        assert!(matches!(out[0], AssetStatus::AlreadyPresent(_)));
        assert_eq!(
            std::fs::read_to_string(p.join(".claude/commands/x.md")).unwrap(),
            "EDITED"
        );
        let _ = std::fs::remove_dir_all(&p);
    }

    #[test]
    fn force_refreshes_existing() {
        let p = tmp();
        write_assets(&p, false, M);
        std::fs::write(p.join(".claude/commands/x.md"), "EDITED").unwrap();
        let out = write_assets(&p, true, M);
        assert!(matches!(out[0], AssetStatus::Refreshed(_)));
        assert_eq!(
            std::fs::read_to_string(p.join(".claude/commands/x.md")).unwrap(),
            "hello"
        );
        let _ = std::fs::remove_dir_all(&p);
    }

    #[test]
    fn rejects_path_escape() {
        let p = tmp();
        let bad: &[(&str, &str)] = &[("../evil.md", "x")];
        let out = write_assets(&p, false, bad);
        assert!(matches!(out[0], AssetStatus::Failed(_, _)));
        assert!(!p.join("../evil.md").exists());
        let _ = std::fs::remove_dir_all(&p);
    }

    #[test]
    fn every_command_has_description_frontmatter() {
        for (path, contents) in CLAUDE_ASSETS {
            assert!(!path.contains(".."), "{path} escapes .claude/");
            if path.starts_with("commands/") {
                assert!(
                    contents.starts_with("---\n") && contents.contains("\ndescription:"),
                    "{path} missing description frontmatter"
                );
            }
        }
    }

    #[test]
    fn every_skill_has_name_and_description() {
        for (path, contents) in CLAUDE_ASSETS {
            if path.starts_with("skills/") {
                assert!(contents.contains("\nname:"), "{path} missing name");
                assert!(
                    contents.contains("\ndescription:"),
                    "{path} missing description"
                );
            }
        }
    }
}
