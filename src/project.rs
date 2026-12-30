//! Project configuration - stores graph settings per project.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::fs;
use tracing::info;

const CONFIG_FILE: &str = ".gng.json";
/// Legacy name from the pre-rebrand period. We read it for back-compat and
/// auto-migrate to CONFIG_FILE on first save, but never create a new one.
const LEGACY_CONFIG_FILE: &str = ".code-graph.json";
const REGISTRY_DIR: &str = ".config/gng";
const REGISTRY_FILE: &str = "projects.json";

/// Project-specific configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// Project name (for display)
    pub name: String,

    /// Graph name in FalkorDB (unique per project)
    pub graph_name: String,

    /// FalkorDB connection
    #[serde(default = "default_host")]
    pub redis_host: String,

    #[serde(default = "default_port")]
    pub redis_port: u16,

    /// Paths to exclude (in addition to defaults)
    #[serde(default)]
    pub exclude_paths: Vec<String>,

    /// Additional file extensions to include
    #[serde(default)]
    pub include_extensions: Vec<String>,

    /// Graph backend: "cozo" (default, embedded) or "falkor" (Redis module, optional UI)
    #[serde(default = "default_backend")]
    pub backend: String,

    /// Whether the user has opted into auto-uploading rendered diagrams to
    /// ganglia.dev on every graph change. Set by `gng init`'s interactive
    /// prompt; persisted so `gng watch` and future runs respect the choice.
    /// `None` means "not asked yet" — treated as opt-out (write local
    /// `.gng/diagrams/*.mmd` only, no upload).
    #[serde(default)]
    pub diagrams_auto_upload: Option<bool>,
}

fn default_host() -> String {
    "localhost".to_string()
}

fn default_port() -> u16 {
    6381 // FalkorDB default
}

fn default_backend() -> String {
    // Cozo is the default — embedded SQLite graph, zero external dependencies.
    // Falkor stays fully supported and is opt-in via `gng init --backend falkor`
    // when the user wants the shared Redis instance or the live web dashboard.
    "cozo".to_string()
}

/// Default directories to exclude from indexing
pub fn default_exclude_paths() -> Vec<String> {
    vec![
        "node_modules".to_string(),
        ".local".to_string(),
        "target".to_string(),
        "dist".to_string(),
        "build".to_string(),
        ".git".to_string(),
        ".claude".to_string(),
        "__pycache__".to_string(),
        "venv".to_string(),
        ".venv".to_string(),
        "vendor".to_string(),
        "coverage".to_string(),
        ".next".to_string(),
        ".nuxt".to_string(),
        ".output".to_string(),
        "*.min.js".to_string(),
        "*.map".to_string(),
        "*.d.ts".to_string(),
    ]
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            name: "unnamed".to_string(),
            graph_name: "code_graph".to_string(),
            redis_host: default_host(),
            redis_port: default_port(),
            exclude_paths: default_exclude_paths(),
            include_extensions: vec![],
            backend: default_backend(),
            diagrams_auto_upload: None,
        }
    }
}

impl ProjectConfig {
    /// Load config from project directory, or create default.
    ///
    /// Looks for the new `.gng.json` first; if that's missing but the legacy
    /// `.code-graph.json` is present, migrate it (rename on disk) so we
    /// drop the old name without losing the user's settings.
    pub async fn load_or_create(project_path: &Path) -> Result<Self> {
        let config_path = project_path.join(CONFIG_FILE);
        let legacy_path = project_path.join(LEGACY_CONFIG_FILE);

        // Migrate legacy → new on first sight, so the rest of the function
        // only deals with one path.
        if !config_path.exists() && legacy_path.exists() {
            if let Err(e) = fs::rename(&legacy_path, &config_path).await {
                info!(
                    "Could not rename legacy config {:?} → {:?}: {} (will fall back to read-only)",
                    legacy_path, config_path, e
                );
            } else {
                info!(
                    "Migrated project config: {:?} → {:?}",
                    legacy_path, config_path
                );
            }
        }

        let read_path = if config_path.exists() {
            Some(config_path.clone())
        } else if legacy_path.exists() {
            Some(legacy_path.clone())
        } else {
            None
        };

        if let Some(p) = read_path {
            info!("Loading project config from {:?}", p);
            let content = fs::read_to_string(&p).await?;
            let mut config: ProjectConfig = serde_json::from_str(&content)?;
            // Translate user-facing backend label back to the engine id.
            config.backend = match config.backend.as_str() {
                "local" | "embedded" => "cozo".to_string(),
                "shared" | "server" => "falkor".to_string(),
                other => other.to_string(),
            };
            Ok(config)
        } else {
            // Create default config based on directory name
            let name = project_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project")
                .to_string();

            let graph_name = format!("{}_code", name.replace(['-', ' ', '.'], "_").to_lowercase());

            let config = ProjectConfig {
                name,
                graph_name,
                ..Default::default()
            };

            // Save to file
            config.save(project_path).await?;
            info!("Created new project config at {:?}", config_path);

            // Auto-create .gngignore if it doesn't exist (back-compat: also
            // recognise legacy `.glignore`, see watcher.rs / cache.rs).
            let ignore_path = project_path.join(".gngignore");
            if !ignore_path.exists() && !project_path.join(".glignore").exists() {
                let ignore_content = "# Ganglia ignore patterns — paths here are excluded from indexing\n\
                    # Syntax: one pattern per line, # for comments\n\
                    \n\
                    # Dependencies\n\
                    node_modules\n\
                    vendor\n\
                    .local\n\
                    \n\
                    # Build outputs\n\
                    target\n\
                    dist\n\
                    build\n\
                    .next\n\
                    .nuxt\n\
                    .output\n\
                    \n\
                    # Tooling (agent worktrees, session state)\n\
                    .claude\n\
                    \n\
                    # Environment & secrets\n\
                    .env*\n\
                    *.key\n\
                    *.pem\n\
                    credentials*\n\
                    \n\
                    # Generated files\n\
                    *.min.js\n\
                    *.map\n\
                    *.d.ts\n\
                    coverage\n\
                    __pycache__\n";
                fs::write(&ignore_path, ignore_content).await?;
                info!("Created .gngignore at {:?}", ignore_path);
            }

            Ok(config)
        }
    }

    /// Save config to project directory.
    ///
    /// `backend` is serialized as the user-facing label (`local`/`shared`)
    /// rather than the internal engine name. `load_or_create` calls
    /// `normalize_backend` on the way back in.
    pub async fn save(&self, project_path: &Path) -> Result<()> {
        let config_path = project_path.join(CONFIG_FILE);
        let mut on_disk = self.clone();
        on_disk.backend = match on_disk.backend.as_str() {
            "falkor" => "shared".to_string(),
            _ => "local".to_string(),
        };
        let content = serde_json::to_string_pretty(&on_disk)?;
        fs::write(&config_path, content).await?;
        Ok(())
    }

    /// Get Redis URL
    #[allow(dead_code)]
    pub fn redis_url(&self) -> String {
        format!("redis://{}:{}", self.redis_host, self.redis_port)
    }
}

/// Entry in the project registry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub name: String,
    pub path: PathBuf,
    pub graph_name: String,
    pub redis_port: u16,
    pub last_accessed: DateTime<Utc>,
    pub nodes: Option<usize>,
    pub edges: Option<usize>,
}

/// Global registry of known projects
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProjectRegistry {
    pub projects: Vec<ProjectEntry>,
}

impl ProjectRegistry {
    /// Get the registry file path
    fn registry_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(REGISTRY_DIR)
            .join(REGISTRY_FILE)
    }

    /// Load the registry from disk
    pub async fn load() -> Result<Self> {
        let path = Self::registry_path();

        if path.exists() {
            let content = fs::read_to_string(&path).await?;
            let registry: ProjectRegistry = serde_json::from_str(&content)?;
            Ok(registry)
        } else {
            Ok(Self::default())
        }
    }

    /// Save the registry to disk
    pub async fn save(&self) -> Result<()> {
        let path = Self::registry_path();

        // Ensure directory exists
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }

        let content = serde_json::to_string_pretty(self)?;
        fs::write(&path, content).await?;
        Ok(())
    }

    /// Register or update a project
    pub async fn register(
        &mut self,
        name: String,
        path: PathBuf,
        graph_name: String,
        redis_port: u16,
        nodes: Option<usize>,
        edges: Option<usize>,
    ) -> Result<()> {
        let canonical_path = path.canonicalize().unwrap_or(path);

        // Update existing or add new
        if let Some(entry) = self.projects.iter_mut().find(|p| p.path == canonical_path) {
            entry.name = name;
            entry.graph_name = graph_name;
            entry.redis_port = redis_port;
            entry.last_accessed = Utc::now();
            entry.nodes = nodes.or(entry.nodes);
            entry.edges = edges.or(entry.edges);
        } else {
            self.projects.push(ProjectEntry {
                name,
                path: canonical_path,
                graph_name,
                redis_port,
                last_accessed: Utc::now(),
                nodes,
                edges,
            });
        }

        // Sort by last accessed (most recent first)
        self.projects
            .sort_by(|a, b| b.last_accessed.cmp(&a.last_accessed));

        // Keep only last 50 projects
        self.projects.truncate(50);

        self.save().await
    }

    /// Remove a project from registry
    pub async fn remove(&mut self, path: &Path) -> Result<bool> {
        let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let len_before = self.projects.len();
        self.projects.retain(|p| p.path != canonical_path);
        let removed = self.projects.len() < len_before;

        if removed {
            self.save().await?;
        }

        Ok(removed)
    }

    /// Find a project by name or path pattern
    pub fn find(&self, query: &str) -> Option<&ProjectEntry> {
        // Try exact name match first
        if let Some(entry) = self.projects.iter().find(|p| p.name == query) {
            return Some(entry);
        }

        // Try exact path match (strip trailing slash to normalise)
        let query_norm = query.trim_end_matches('/');
        if let Some(entry) = self
            .projects
            .iter()
            .find(|p| p.path.to_string_lossy().trim_end_matches('/') == query_norm)
        {
            return Some(entry);
        }

        // Try path contains (partial / substring match)
        if let Some(entry) = self
            .projects
            .iter()
            .find(|p| p.path.to_string_lossy().contains(query))
        {
            return Some(entry);
        }

        // Try index (1-based)
        if let Ok(idx) = query.parse::<usize>()
            && idx > 0
            && idx <= self.projects.len()
        {
            return Some(&self.projects[idx - 1]);
        }

        None
    }

    /// List all projects
    pub fn list(&self) -> &[ProjectEntry] {
        &self.projects
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_exclude_paths_not_empty() {
        let defaults = default_exclude_paths();
        assert!(
            !defaults.is_empty(),
            "Default exclude paths should not be empty"
        );
        assert!(defaults.contains(&"node_modules".to_string()));
        assert!(defaults.contains(&"target".to_string()));
        assert!(defaults.contains(&".local".to_string()));
        assert!(defaults.contains(&"dist".to_string()));
        assert!(defaults.contains(&".git".to_string()));
        // .claude holds agent worktrees + session state; never index it.
        assert!(defaults.contains(&".claude".to_string()));
    }

    #[test]
    fn test_project_config_default_has_excludes() {
        let config = ProjectConfig::default();
        assert!(
            !config.exclude_paths.is_empty(),
            "Default ProjectConfig should have exclude_paths"
        );
        assert!(config.exclude_paths.contains(&"node_modules".to_string()));
    }

    #[test]
    fn test_project_config_default_values() {
        let config = ProjectConfig::default();
        assert_eq!(config.redis_host, "localhost");
        assert_eq!(config.redis_port, 6381);
        assert_eq!(config.name, "unnamed");
    }

    #[test]
    fn test_project_config_default_backend_is_cozo() {
        // Cozo is the default backend — embedded, zero-install, works out of the box.
        // Falkor stays fully supported as opt-in via `gng init --backend falkor`.
        let config = ProjectConfig::default();
        assert_eq!(config.backend, "cozo", "default backend must be cozo");
    }

    #[test]
    fn test_project_config_roundtrip_preserves_backend() {
        // Writing + reading config should round-trip the backend field
        let config = ProjectConfig {
            name: "test".to_string(),
            graph_name: "test_code".to_string(),
            backend: "falkor".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        let loaded: ProjectConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.backend, "falkor");
    }

    #[test]
    fn test_project_config_deserialize_missing_backend_defaults_to_local() {
        // Legacy configs without a backend field deserialize to the current
        // default. The default switched to local (embedded) in 0.5.x to make
        // first-run zero-install — users can still opt into shared.
        let legacy_json = r#"{
            "name": "legacy",
            "graph_name": "legacy_code",
            "redis_host": "localhost",
            "redis_port": 6381,
            "exclude_paths": [],
            "include_extensions": []
        }"#;
        let loaded: ProjectConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(
            loaded.backend, "cozo",
            "legacy configs default to local backend (cozo engine)"
        );
    }
}
