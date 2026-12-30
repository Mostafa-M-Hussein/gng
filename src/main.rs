#![recursion_limit = "512"]
//! gng — Ganglia: real-time code knowledge graph + MCP server
//!
//! Indexes a codebase into a navigable call graph (local or shared backend)
//! and exposes it to AI coding assistants through the Model Context Protocol.

// See the `tikv-jemallocator` note in Cargo.toml.
#[cfg(target_os = "linux")]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

mod agenda;
mod agent;
mod alerts;
mod analyze;
mod authorship;
mod backend;
mod cache;
mod cfg_resolver;
mod change_detector;
mod code_mode;
mod compress;
mod conductor;
mod config;
mod config_resolver;
mod consult;
mod cozo_store;
mod cpg;
mod custom_rules;
mod daemon;
mod daemon_health;
mod dataflow_resolver;
mod db_lineage;
mod deadgame;
mod diagrams;
mod diagrams_ai;
mod diagrams_er;
mod dispatch_watcher;
mod doc_parser;
mod doc_sync;
mod doctor;
mod edge_provenance;
mod embeddings;
mod export;
mod ganglion;
mod graph;
mod graph_store;
mod guard;
mod hierarchy;
mod hook_cmd;
mod hooks;
mod infra;
mod install;
mod intent;
mod license;
#[allow(dead_code)]
mod llm;
mod llm_provider;
mod local_memory;
mod mcp;
mod mcp_config;
mod memory_server;
mod narrate;
mod notifications;
mod ownership;
mod parser;
mod pattern_reasoning;
mod patterns;
mod plan;
mod policy;
mod progress;
mod project;
mod prompt_components;
mod provenance;
mod recall_cli;
mod recall_picker;
mod remote;
mod reuse;
mod runtime;
mod sbom;
mod scaffold;
mod server;
mod service_map;
mod session_memory;
mod signal_cli;
mod snapshot;
mod squad_cap;
mod stack_detector;
mod state_writer;
mod store;
mod synapse_extractor;
mod sync_state;
mod synthesize;
mod taint;
mod taint_interproc;
mod test_coverage;
mod textscore;
mod tokens;
mod tool_policy;
mod update;
mod update_check;
mod usage_reporter;
mod watcher;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use redis::aio::ConnectionManager;
use std::path::PathBuf;
use tracing::{Level, info};
use tracing_subscriber::FmtSubscriber;

#[derive(Parser, Debug)]
#[command(name = "gng")]
#[command(about = "Ganglia — code graph + MCP server for AI coding assistants")]
// Version carries the build's git SHA. Two binaries three days apart both
// reported "gng 0.9.194", so a stale install looked identical to a current one
// and only mtime distinguished them.
#[command(version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GNG_BUILD_SHA"), ")"))]
struct Args {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Directory to watch (for watch command without subcommand)
    #[arg(short, long)]
    path: Option<PathBuf>,

    /// Graph service host (shared backend only)
    #[arg(
        long = "graph-host",
        alias = "redis-host",
        value_name = "HOST",
        default_value = "localhost"
    )]
    redis_host: String,

    /// Graph service port (shared backend only)
    #[arg(
        long = "graph-port",
        alias = "redis-port",
        value_name = "PORT",
        default_value = "6381"
    )]
    redis_port: u16,

    /// Named graph within the shared backend
    #[arg(long)]
    graph_name: Option<String>,

    /// Batch flush interval in milliseconds
    #[arg(long, default_value = "100")]
    flush_interval_ms: u64,

    /// Enable verbose logging
    #[arg(short, long)]
    verbose: bool,
}

#[derive(clap::Subcommand, Debug)]
enum SkillsCmd {
    /// Write any missing skills/commands into <project>/.claude/ (use --force to refresh existing).
    Sync {
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(clap::Subcommand, Debug)]
enum GgRemoteCmd {
    /// Set the registry remote URL.
    Add { url: String },
    /// Publish a feature to the remote.
    Push {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Fetch a published feature and register it locally.
    Pull { name: String },
    /// Discover published features by name/summary.
    Search {
        query: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List everything published on the remote.
    List {
        #[arg(long)]
        json: bool,
    },
}

/// clap value_parser for `gg chapter --sub`: rejects the "(none)" sentinel, which `book`
/// reserves to mean "explicitly ungrouped" in the assembled markdown.
fn reject_reserved_sub_name(s: &str) -> Result<String, String> {
    if s.trim() == "(none)" {
        Err("\"(none)\" is a reserved sub-feature name".to_string())
    } else {
        Ok(s.to_string())
    }
}

#[derive(clap::Subcommand, Debug)]
enum GgCmd {
    /// Capture the current feature as a Ganglion.
    Save {
        #[arg(long)]
        name: Option<String>,
        /// Restrict capture to these file paths only (repeatable). Default: all changed files.
        #[arg(long = "include-file", value_name = "PATH")]
        include_file: Vec<String>,
        /// Exclude a symbol by leaf name from the captured set (repeatable).
        #[arg(long = "exclude-symbol", value_name = "NAME")]
        exclude_symbol: Vec<String>,
        /// Short intent statement: why this feature exists, what it does.
        #[arg(long)]
        intent: Option<String>,
        /// Inline design notes (markdown). Travels with the feature in every bundle.
        #[arg(long)]
        notes: Option<String>,
        /// Read design notes from a file (e.g. exported chat log). Overrides --notes if both given.
        #[arg(long = "notes-file", value_name = "PATH")]
        notes_file: Option<std::path::PathBuf>,
    },

    /// Show full descriptor + notes for a feature.
    Show {
        /// Feature name or id (matches against name or id prefix).
        name: String,
    },
    /// Terminal book reader: renders `notes` as preface + numbered,
    /// timestamped chapters, then pipes it through `$PAGER` (fallback
    /// `less -R`) when stdout is a TTY, or prints plain text otherwise
    /// (non-TTY / piped / `--no-pager`). `--export` writes the raw book
    /// markdown to a file instead of paging.
    Book {
        name: String,
        #[arg(long, value_name = "PATH")]
        export: Option<std::path::PathBuf>,
        #[arg(long)]
        no_pager: bool,
    },
    /// List / search the feature timeline.
    Log {
        query: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        verbose: bool,
    },
    /// Remove a feature with graph impact analysis (dry-run unless --apply).
    Rollback {
        name: String,
        #[arg(long)]
        apply: bool,
    },
    /// Bring a feature in / return a rolled-back one (dry-run unless --apply).
    Pull {
        target: String,
        #[arg(long)]
        apply: bool,
    },
    /// Share a feature out as a portable bundle.
    Push {
        name: String,
        #[arg(long)]
        file: Option<String>,
    },
    /// Publish / discover / fetch features through a shared git remote (the hub).
    Remote {
        #[command(subcommand)]
        cmd: GgRemoteCmd,
    },
    /// Append a narrated chapter to the current session's book journal.
    Chapter {
        text: String,
        #[arg(long = "tag")]
        tag: Vec<String>,
        /// Sub-feature name grouping this chapter under a section in `gg show` / the book
        /// markdown. Empty string is treated as ungrouped. "(none)" is reserved.
        #[arg(long = "sub", value_parser = reject_reserved_sub_name)]
        sub: Option<String>,
    },
    /// Install or remove the Ganglion book hooks (Stop + UserPromptSubmit).
    Watch {
        #[command(subcommand)]
        cmd: GgWatchCmd,
    },
    /// (hook target) Auto-capture a book at session end. Reads Stop payload on stdin.
    AutoCapture,
    /// (hook target) Record the current session pointer. Reads hook payload on stdin.
    SessionPointer,
    /// Remove `#GG:` inline marker comments from source files. Dry-run by
    /// default (prints what would change, touches nothing); pass `--apply` to
    /// actually rewrite files. Never staged/committed automatically, never run
    /// from a hook — a separate, manual, explicit command.
    StripMarkers {
        /// `base..head` to scan; defaults to the same range capture() would use
        /// (the previous Ganglion's head_ref, or a merge-base on the first capture).
        #[arg(long)]
        range: Option<String>,
        /// Actually rewrite files. Without this flag, nothing on disk changes.
        #[arg(long)]
        apply: bool,
    },
    /// Recall matching chapters across every captured feature (lazy keyword scan).
    Recall {
        query: String,
        #[arg(long, default_value_t = 5)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Subcommand, Debug)]
enum GgWatchCmd {
    Install {
        #[arg(long, default_value = "project")]
        scope: String,
    },
    Uninstall {
        #[arg(long, default_value = "project")]
        scope: String,
    },
}

#[derive(Subcommand, Debug)]
enum Commands {
    // ─────────────────────────────────────────────────────────────────────
    // Graph & indexing
    // ─────────────────────────────────────────────────────────────────────
    /// Watch a directory and build the code graph
    Watch {
        /// Directory to watch
        path: PathBuf,
    },

    /// Ganglion — features as portable, removable objects (save/log/rollback/pull/push).
    Gg {
        #[command(subcommand)]
        cmd: GgCmd,
    },

    /// Internal: native hook handlers invoked from .claude/settings.json. Reads
    /// the Claude Code hook JSON on stdin, writes the decision JSON on stdout.
    /// Dependency-free replacement for the old python3 hook scripts.
    #[command(hide = true)]
    Hook {
        /// Which hook: ban-memory | precompact | recall-nudge | save-nudge | block
        name: String,
        /// Trailing marker/args (ignored) — kept in the command for hook detection.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },

    /// Initialize a new project configuration
    Init {
        /// Directory to initialize
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Project name
        #[arg(short, long)]
        name: Option<String>,

        /// Force overwrite existing CLAUDE.md
        #[arg(short, long)]
        force: bool,

        /// Graph backend: "local" (default, embedded, zero-install) or "shared" (server-backed, enables the web dashboard)
        #[arg(long, default_value = "local")]
        backend: String,
    },

    /// Write/refresh gng's shipped skills + slash commands in this project's .claude/.
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },

    /// Show graph statistics
    Stats {
        /// Directory of the project
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
    },

    /// Delete cached graphs whose project no longer exists on disk
    CachePrune {
        /// List what would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,
    },

    /// Export the code graph to a JSON file
    Export {
        /// Directory of the project
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// Output file path
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Import a code graph from a JSON file
    Import {
        /// JSON file to import
        input: PathBuf,

        /// Graph name to import into (overrides file setting)
        #[arg(short, long)]
        graph_name: Option<String>,
    },

    /// List known projects
    List,

    /// Remove a project from the registry
    Forget {
        /// Project name, path, or index
        project: String,
    },

    // ─────────────────────────────────────────────────────────────────────
    // MCP server & editor integration
    // ─────────────────────────────────────────────────────────────────────
    /// Start MCP server for AI assistant integration
    Mcp {
        /// Directory of the project (default: current directory)
        #[arg(default_value = ".", value_name = "PATH")]
        path: PathBuf,

        /// Same as the positional PATH; kept for back-compat with
        /// `claude mcp add` configs that pass `-p .`. Hidden from help.
        #[arg(short = 'p', long = "path-flag", value_name = "PATH", hide = true)]
        path_flag: Option<PathBuf>,

        /// Compression mode (none, toon, summarize, smart, minify)
        #[arg(long, default_value = "none")]
        compress: String,

        /// Skip the auto-index pass on startup. Useful in headless / CI
        /// environments where the project tree is mounted read-only or
        /// likely to churn under the MCP (worktree swaps, container
        /// rebuilds). The graph is whatever the previous run left behind.
        #[arg(long)]
        no_watch: bool,

        /// Internal flag — set by the supervisor when spawning the real
        /// server process. Disables the supervisor loop so we don't nest.
        #[arg(long, hide = true)]
        supervised: bool,
    },

    /// Manage the background daemon (one shared MCP process per project)
    Daemon {
        /// Action: start | stop | status
        #[arg(default_value = "status")]
        action: String,

        /// Project directory (daemon runs against this root)
        #[arg(short = 'p', long, default_value = ".")]
        path: PathBuf,

        /// Skip auto-index on daemon startup
        #[arg(long)]
        no_watch: bool,
    },

    /// Install MCP server into Claude Code
    Install {
        /// Install globally for all projects
        #[arg(long)]
        global: bool,

        /// Graph service port (shared backend only)
        #[arg(long, default_value = "6381")]
        redis_port: u16,

        /// Compression mode (none, toon, summarize, smart, minify)
        #[arg(long, default_value = "smart")]
        compress: String,
    },

    /// Uninstall MCP server from Claude Code
    Uninstall {
        /// Uninstall from global config
        #[arg(long)]
        global: bool,
    },

    /// Register gng as an MCP server in ~/.claude.json (idempotent).
    /// Touches only the MCP wiring — does NOT create .gng/ or CLAUDE.md.
    /// Useful when ~/.claude.json was wiped, in CI sanity checks, or after
    /// installing a new gng binary on a host that already has indexed projects.
    /// Equivalent invocation: `gng mcp register`.
    #[command(hide = true)]
    Register,

    /// Diagnose broken MCP wiring: client configs, gng binary, index,
    /// stale pidfile/daemon socket, Claude Code scope conflicts.
    /// One line per check (PASS/WARN/FAIL/SKIP); exits non-zero on any FAIL.
    Doctor {
        /// Project directory to check
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
    },

    /// Kill the MCP server process for a project
    Kill {
        /// Directory of the project
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// Kill all projects' MCP instances
        #[arg(long)]
        all: bool,
    },

    /// Intercept built-in tool calls and redirect to Ganglia MCP tools
    Guard {
        /// Remove ganglia hooks from .claude/settings.json
        #[arg(long)]
        off: bool,
        /// Show which tools are currently blocked
        #[arg(long)]
        status: bool,
    },

    /// Install memory-discipline hooks into global ~/.claude/settings.json.
    /// Enforces code_memory recall/save discipline across all sessions.
    Hooks {
        /// Remove ganglia memory hooks from ~/.claude/settings.json
        #[arg(long)]
        off: bool,
        /// Show which hooks are currently active
        #[arg(long)]
        status: bool,
    },

    /// List all available MCP tools
    Tools,

    /// Render or list project-aware prompt components.
    ///
    /// Prompt components are Markdown templates with {{slots}} that auto-fill
    /// from the call graph (callers, callees, body, tests, etc.). The output
    /// is meant to be piped or pasted directly into an AI coding assistant.
    Prompt {
        #[command(subcommand)]
        cmd: PromptCmd,
    },

    // ─────────────────────────────────────────────────────────────────────
    // Analysis & visualization
    // ─────────────────────────────────────────────────────────────────────
    /// Analyze a PR or diff and emit a structural impact report.
    ///
    /// Powers the GitHub Action + GitHub App. Reads `base..head` from git,
    /// finds which indexed symbols were touched, fetches callers and impact
    /// from the graph, and prints JSON (default) or Markdown.
    ///
    /// Examples:
    ///   gng analyze --pr --base origin/main --head HEAD
    ///   gng analyze --pr --base abc123 --head def456 --format markdown
    Analyze {
        /// Run in PR mode (currently the only mode).
        #[arg(long)]
        pr: bool,

        /// Project directory.
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// Base git ref (default: origin/main if it exists, else HEAD~1).
        #[arg(long)]
        base: Option<String>,

        /// Head git ref (default: HEAD).
        #[arg(long, default_value = "HEAD")]
        head: String,

        /// Output format: `json` (default) or `markdown`.
        #[arg(long, default_value = "json")]
        format: String,

        /// Max callers to list per symbol.
        #[arg(long, default_value = "5")]
        max_callers: usize,

        /// Depth for transitive impact analysis.
        #[arg(long, default_value = "2")]
        impact_depth: u32,
    },

    /// Conductor — detect semantic conflicts between two git refs (worktree/PR).
    ///
    /// `gng conductor --ci <base> <head>` compares two refs against their
    /// merge-base and exits non-zero when a contract change on one side breaks
    /// callers on the other (a clean git merge that breaks the build).
    Conductor {
        /// CI mode: compare two refs and exit non-zero on conflict.
        #[arg(long)]
        ci: bool,

        /// Daemon mode: serve conflict queries over a unix socket.
        #[arg(long)]
        daemon: bool,

        /// Suggest where to build a feature: --suggest "add OAuth login".
        #[arg(long)]
        suggest: Option<String>,

        /// Plan a feature with the LLM, grounded in your code: --plan "add OAuth".
        #[arg(long)]
        plan: Option<String>,

        /// Build the embedding index so --suggest ranks by meaning, not keywords.
        #[arg(long)]
        embed_index: bool,

        /// Decompose a feature into independent swarm subtasks: --decompose "add OAuth".
        #[arg(long)]
        decompose: Option<String>,

        /// Max subtasks for --decompose (default 4).
        #[arg(long, default_value_t = 4)]
        agents: usize,

        /// Plan an agent swarm for a feature: --swarm "add OAuth" (preview for now).
        #[arg(long)]
        swarm: Option<String>,

        /// Preview only — don't create worktrees or launch agents.
        #[arg(long)]
        dry_run: bool,

        /// Execute the swarm: create worktrees + claims (default is preview).
        #[arg(long)]
        run: bool,

        /// With --run, also launch an agent per worktree in a detached tmux session.
        #[arg(long)]
        launch: bool,

        /// Agent backend for --launch: claude | codex | aider | gemini | <custom command>.
        #[arg(long, default_value = "claude")]
        backend: String,

        /// Gate + merge a swarm's agent branches (reads .conductor/swarm.json):
        /// preview by default, add --run to merge the green ones into the base.
        #[arg(long)]
        swarm_merge: bool,

        /// Socket path for --daemon (default: <path>/.gng/conductor.sock).
        #[arg(long)]
        socket: Option<PathBuf>,

        /// Repository directory.
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// Base git ref (required for --ci).
        base: Option<String>,

        /// Head git ref (required for --ci).
        head: Option<String>,

        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,

        /// Trip the gate (exit 1) at/above this severity: low|med|high.
        #[arg(long, default_value = "med")]
        fail_on: String,
    },

    /// Generate a readable, book-style changelog (`BOOK.md`) over a git range.
    ///
    /// Splits the range into release chapters (one per tag, or per commit when
    /// the range has no tags), reuses the analyze impact engine for the
    /// structural facts, and narrates each chapter as plain prose via the
    /// configured LLM provider (falls back to a deterministic template offline).
    ///
    ///   gng narrate --from v1.2.0 --to HEAD
    ///   gng narrate --from v1.0.0 --to v2.0.0 -o RELEASES.md
    ///   gng narrate --per commit --max-chapters 30
    Narrate {
        /// Project directory.
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// Lower bound (default: earliest tag reachable from --to, else root).
        #[arg(long)]
        from: Option<String>,

        /// Upper bound git ref (default: HEAD).
        #[arg(long, default_value = "HEAD")]
        to: String,

        /// Output file.
        #[arg(short, long, default_value = "BOOK.md")]
        output: PathBuf,

        /// Chapter granularity: `release` (per tag, default) or `commit`.
        #[arg(long, default_value = "release")]
        per: String,

        /// Skip the LLM and render the deterministic template only.
        #[arg(long)]
        offline: bool,

        /// Cap on chapters (commit mode keeps the most recent N).
        #[arg(long, default_value = "50")]
        max_chapters: usize,

        /// Max callers to list per symbol.
        #[arg(long, default_value = "5")]
        max_callers: usize,

        /// Depth for transitive impact analysis.
        #[arg(long, default_value = "2")]
        impact_depth: u32,
    },

    /// Emit Mermaid diagrams of the indexed call graph into `.gng/diagrams/`.
    ///
    /// Writes `architecture.mmd` (module-level), `hotspots.mmd` (top-50
    /// fan-in functions + their top-3 callers), and `manifest.json`.
    Diagrams {
        /// Project directory.
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Write `.mmd` files only; skip upload to api.ganglia.dev.
        #[arg(long)]
        no_upload: bool,
    },

    /// Start a live visualization web server
    Serve {
        /// Directory of the project
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// Port to run the server on
        #[arg(long, default_value = "3333")]
        port: u16,
    },

    /// Open dashboard for a project
    Dashboard {
        /// Project name, path, or index (from list)
        #[arg(default_value = "1")]
        project: String,

        /// Port for the dashboard
        #[arg(long, default_value = "3333")]
        port: u16,
    },

    /// Classify a free-form prompt against the curated intent template list
    /// and print the recommended MCP tool as JSON. Used by UserPromptSubmit
    /// hooks to nudge LLMs toward Ganglia tools.
    ///
    /// Examples:
    ///   gng intent "who calls processPayment"
    ///   gng intent "what breaks if I change X" --hint
    ///   gng intent "find dead code" --enforce
    ///   echo "show me the login function" | gng intent -
    ///   gng intent install-hook   # writes UserPromptSubmit hook to .claude
    #[command(hide = true)]
    Intent {
        /// The prompt to classify. Use "-" to read from stdin, or
        /// "install-hook" / "uninstall-hook" / "hook" to manage the
        /// Claude Code UserPromptSubmit hook integration.
        prompt: String,
        /// Print a single-line `<gng-hint>...</gng-hint>` for direct
        /// injection by a UserPromptSubmit hook. Soft suggestion only.
        #[arg(long, conflicts_with_all = ["enforce", "exec"])]
        hint: bool,
        /// Like --hint but escalates to a binding `<gng-directive>` when
        /// confidence is above --threshold. Below threshold falls back to
        /// a soft hint. Default threshold is 0.9. (Phase 2 enforcement.)
        #[arg(long, conflicts_with = "exec")]
        enforce: bool,
        /// Phase 3: for high-confidence intents in the safe-preflight
        /// allowlist, actually run the tool now and emit `<gng-result>`
        /// instead of a directive — saves the LLM a round-trip. Falls back
        /// to enforce-style directive on classifier miss or tool error.
        #[arg(long)]
        exec: bool,
        /// Confidence cutoff for enforce/exec mode (0.0–1.0). Default 0.9.
        #[arg(long, default_value_t = 0.9)]
        threshold: f32,
        /// Install scope when `prompt = install-hook|uninstall-hook`.
        /// `project` writes to <cwd>/.claude/settings.json; `global` writes
        /// to ~/.claude/settings.json.
        #[arg(long, default_value = "project")]
        scope: String,
    },

    /// Token counting and efficiency analysis
    Tokens {
        /// Text to analyze (or - for stdin)
        #[arg(default_value = "-")]
        input: String,

        /// Compare with TOON format
        #[arg(long)]
        toon: bool,

        /// Model for cost estimation
        #[arg(long, default_value = "claude-sonnet-4")]
        model: String,
    },

    /// Compress text using smart compression
    #[command(hide = true)]
    Compress {
        /// Text to compress (or - for stdin)
        #[arg(default_value = "-")]
        input: String,

        /// Compression mode (toon, summarize, smart, minify)
        #[arg(short, long, default_value = "smart")]
        mode: String,

        /// Show stats only (don't output compressed text)
        #[arg(long)]
        stats: bool,
    },

    // ─────────────────────────────────────────────────────────────────────
    // Biography synthesis
    // ─────────────────────────────────────────────────────────────────────
    /// Synthesize narrative biographies for code entities at function, file,
    /// and module levels. Levels run in dependency order (functions → files →
    /// modules) so bottom-up hash propagation is always consistent.
    ///
    /// Provider selection: GL_TEXT_PROVIDER (ollama|cloud|none).
    /// When no provider is configured synthesis runs in hash-only mode —
    /// bio_hashes are stored but bio_text is empty.
    ///
    /// Examples:
    ///   gng synthesize --all
    ///   gng synthesize --dirty --level file
    ///   gng synthesize --all --level function --path /my/project
    #[command(hide = true)]
    Synthesize {
        /// Project directory.
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// Re-synthesize every entity even if its hash is unchanged.
        #[arg(long, conflicts_with = "dirty")]
        all: bool,

        /// Only synthesize entities whose computed hash differs from the stored
        /// hash (default behaviour — same as omitting both flags).
        #[arg(long)]
        dirty: bool,

        /// Which level(s) to synthesize. Comma-separated list of:
        /// function | file | module | all (default). Example: --level function,file
        #[arg(long, default_value = "all")]
        level: String,
    },

    // ─────────────────────────────────────────────────────────────────────
    // Memory & insights
    // ─────────────────────────────────────────────────────────────────────
    /// Run and supervise a swarm of agents (interactive multiplexer).
    Squad {
        #[command(subcommand)]
        cmd: Option<conductor::squad::SquadCmd>,
    },
    Recall {
        #[command(subcommand)]
        cmd: recall_cli::RecallCmd,
    },

    /// Manage the cortex remote that `gng signal` / `gng absorb` talk to.
    Remote {
        #[command(subcommand)]
        cmd: signal_cli::RemoteCmd,
    },

    /// Push unsignaled engrams to the configured cortex remote.
    #[command(hide = true)]
    Signal(signal_cli::SignalArgs),

    /// Mirror cortex state down to this machine's local engram store.
    #[command(hide = true)]
    Absorb(signal_cli::AbsorbArgs),

    /// What's unsignaled, what was last signaled — git-status for engrams.
    #[command(hide = true)]
    Pulse,

    /// Smelt prose into graph-linked insights (extract structured triples via LLM)
    Smelt {
        /// Text to smelt (or - for stdin, or a file path)
        #[arg(default_value = "-")]
        input: String,

        /// Minimum confidence threshold (0.0-1.0)
        #[arg(long, default_value = "0.5")]
        min_confidence: f64,

        /// Prune old, never-recalled insights instead of smelting
        #[arg(long)]
        prune: bool,

        /// Show stats only
        #[arg(long)]
        stats: bool,

        /// Max age in days for pruning
        #[arg(long, default_value = "30")]
        days: u32,
    },

    /// Manage session checkpoints (save/restore/status/list)
    Checkpoint {
        /// Action: save | restore | status | list
        #[arg(default_value = "status")]
        action: String,

        /// Project directory
        #[arg(short = 'p', long, default_value = ".")]
        path: PathBuf,
    },

    /// Internal: runs the managed cloud-memory server. Hidden from the
    /// command list — Ganglia operates this; end users get cloud memory
    /// out of the box and never need to start it themselves.
    #[command(hide = true)]
    MemoryServer {
        /// Address to bind on. Default 127.0.0.1 for local-only; set
        /// 0.0.0.0 when fronting with Caddy/nginx on a public host.
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,

        /// Port to listen on. 8000 matches gng's default
        /// `GL_MEMOS_SELF_HOSTED=true` → `http://localhost:8000/product`.
        #[arg(long, default_value = "8000")]
        port: u16,

        /// Optional bearer token. When set, every request must include
        /// `Authorization: Bearer <token>` (or `Token <token>`). When
        /// omitted, falls back to `GL_MEMOS_SERVER_TOKEN`; when both are
        /// empty, runs unauthenticated (only safe behind a private bind).
        #[arg(long)]
        token: Option<String>,

        /// Storage backend. Default `jsonl` (no extra services).
        /// Use `falkor` for FalkorDB on `redis://127.0.0.1:6381/`,
        /// or `falkor:redis://host:port/` for a custom endpoint.
        #[arg(long, default_value = "jsonl")]
        backend: String,
    },

    // ─────────────────────────────────────────────────────────────────────
    // Agent & planning
    // ─────────────────────────────────────────────────────────────────────
    /// Agent orchestration system
    Agent {
        #[command(subcommand)]
        action: AgentCommands,
    },

    /// Plan observability utilities
    #[command(hide = true)]
    Plan {
        #[command(subcommand)]
        action: PlanCommands,
    },

    // ─────────────────────────────────────────────────────────────────────
    // Account & maintenance
    // ─────────────────────────────────────────────────────────────────────
    /// Activate this machine. Opens a browser to ganglia.dev to approve; falls
    /// back to manual paste if you pass a key. For headless/SSH, use
    /// `gng login --key <your-key>`.
    Login {
        /// Activation key. Accepts both positional (`gng login <key>`) and
        /// flag (`gng login --key <key>`) forms — the activation message in
        /// the rest of the CLI uses the positional form.
        #[arg(value_name = "KEY")]
        key_positional: Option<String>,

        /// Activation key (alternate flag form for scripts).
        #[arg(long = "key", value_name = "KEY")]
        key: Option<String>,

        /// Don't try to open a browser (for SSH / containers). Prints the URL
        /// + code and polls until you approve from another machine.
        #[arg(long)]
        no_browser: bool,
    },

    /// Remove the saved license key and deactivate this machine
    Logout,

    /// Show the currently active license tier + key (partial)
    Whoami,

    /// Show current token usage and subscription details
    Usage {
        /// Per-tool call counts from the local tally instead of the account summary
        #[arg(long)]
        tools: bool,
    },

    /// Check for a newer release and replace this binary in place
    Update {
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum PromptCmd {
    /// List shipped prompt components.
    List,
    /// Render a single component for a target symbol; prints Markdown to stdout.
    Run {
        /// Component name (see `gng prompt list`).
        name: String,
        /// Symbol the component is about (function/class/method name).
        target: String,
        /// Project directory.
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum PlanCommands {
    /// Dump .gng/state.json to stdout
    StateDump {
        /// If pending_notifications is non-empty, print a human-readable warning block; exit 0 either way
        #[arg(long)]
        human_stranded: bool,
    },
}

#[derive(Subcommand, Debug)]
enum AgentCommands {
    /// Start the agent orchestrator
    Start {
        /// Project path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// WAL directory for crash recovery
        #[arg(long)]
        wal_dir: Option<PathBuf>,
    },

    /// Submit a new task to the orchestrator
    Submit {
        /// Task name
        name: String,

        /// Task description
        #[arg(short, long)]
        description: Option<String>,

        /// Task type (plan, implement, test, review, debug, research, deliberation)
        #[arg(short, long, default_value = "implement")]
        task_type: String,

        /// Priority (low, normal, high, critical)
        #[arg(short, long, default_value = "normal")]
        priority: String,

        /// Dependencies (comma-separated task IDs)
        #[arg(long)]
        depends_on: Option<String>,

        /// Input JSON
        #[arg(long)]
        input: Option<String>,
    },

    /// Show task status
    Status {
        /// Task ID (optional, shows all if not provided)
        task_id: Option<String>,

        /// Show detailed state history
        #[arg(long)]
        history: bool,
    },

    /// Start a worker process to claim and execute tasks
    Worker {
        /// Worker ID
        #[arg(short, long)]
        id: Option<String>,

        /// Maximum concurrent tasks
        #[arg(long, default_value = "1")]
        concurrency: usize,

        /// Task types to handle (comma-separated)
        #[arg(long)]
        types: Option<String>,
    },

    /// List all tasks
    List {
        /// Filter by state (created, pending, ready, in_progress, completed, failed)
        #[arg(short, long)]
        state: Option<String>,

        /// Show only tasks for this agent
        #[arg(long)]
        agent: Option<String>,
    },

    /// Run health checks on the orchestrator
    Health {
        /// Fix detected issues automatically
        #[arg(long)]
        fix: bool,
    },

    /// Run an OpenHands autonomous agent preset
    Run {
        /// Preset name (lint-fix, dead-code, doc-gen, review, knowledge-crawl, test-gaps)
        /// or "list" to show all presets
        preset: String,

        /// Project path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// Override LLM model
        #[arg(long)]
        model: Option<String>,

        /// Preview prompt without running
        #[arg(long)]
        dry_run: bool,

        /// Save results to file
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Run an OpenHands agent with a custom prompt
    Prompt {
        /// Custom prompt text
        prompt: String,

        /// Project path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,

        /// Override LLM model
        #[arg(long)]
        model: Option<String>,

        /// Preview without running
        #[arg(long)]
        dry_run: bool,
    },

    /// Start a deliberation session for a task
    Deliberate {
        /// Task name or description to deliberate on
        task: String,

        /// Confidence threshold (0.0-1.0)
        #[arg(long, default_value = "0.8")]
        confidence: f32,

        /// Agreement threshold (0.0-1.0)
        #[arg(long, default_value = "0.75")]
        agreement: f32,

        /// Maximum deliberation rounds
        #[arg(long, default_value = "3")]
        max_rounds: u32,

        /// Run in simulation mode (auto-generate opinions)
        #[arg(long)]
        simulate: bool,
    },
}

const SENTRY_DSN: &str = "https://a25e496d97a115f6d6e239b2686d6e8a@o4507400087076864.ingest.de.sentry.io/4511387826126928";

/// Initialise Sentry. Panic handler installed automatically by sentry::init.
/// Set GL_SENTRY_DSN=0 to disable (CI / offline environments).
/// Query strings are scrubbed from breadcrumb URLs so license keys never reach Sentry.
fn init_sentry() -> Option<sentry::ClientInitGuard> {
    let dsn = std::env::var("GL_SENTRY_DSN").unwrap_or_else(|_| SENTRY_DSN.to_string());
    if dsn.trim().is_empty() || dsn == "0" {
        return None;
    }
    Some(sentry::init((
        dsn,
        sentry::ClientOptions {
            release: Some(format!("gng@{}", env!("CARGO_PKG_VERSION")).into()),
            environment: std::env::var("GL_ENV").ok().map(Into::into),
            // Don't ship request bodies / IPs by default — privacy-first.
            send_default_pii: false,
            // Drop query strings before they hit Sentry — license keys live there.
            before_breadcrumb: Some(std::sync::Arc::new(|mut bc| {
                if let Some(url) = bc.data.get("url").and_then(|v| v.as_str())
                    && let Some(q) = url.find('?')
                {
                    bc.data.insert(
                        "url".to_string(),
                        serde_json::Value::String(url[..q].to_string()),
                    );
                }
                Some(bc)
            })),
            ..Default::default()
        },
    )))
}

#[tokio::main]
async fn main() -> Result<()> {
    // Sentry first — installs the panic handler before any other code runs.
    // The guard MUST live for the whole process; dropping it loses pending events.
    let _sentry_guard = init_sentry();

    // EPIPE-aware top-level panic hook. Rust's println!/eprintln! panic with
    // "failed printing to stderr: Broken pipe" when the parent closes the
    // pipe (Claude Code shutdown, idle disconnect, etc.). Without this
    // wrapper the MCP supervisor crashes mid-restart, leaving the AI client
    // with a permanently dead MCP. Detect that specific panic and exit 0:
    // intentional shutdown, not a crash. All other panics chain to the
    // previous hook (Sentry / mcp::run override).
    {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let msg = info
                .payload()
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| info.payload().downcast_ref::<&str>().copied())
                .unwrap_or("");
            if msg.contains("Broken pipe") || msg.contains("os error 32") {
                // Pipe is gone; nothing useful left to do. Exit before the
                // supervisor's `eprintln!` chain triggers a panic cascade.
                std::process::exit(0);
            }
            prev(info);
        }));
    }

    let args = Args::parse();

    // Capture the install-time channel tag (GANGLIA_REF) as early as possible,
    // before the activation gate can short-circuit `gng install` on a fresh
    // machine. First write wins; mirrors install.sh --ref for the npm/npx path.
    license::persist_install_ref_from_env();

    // Hooks fire on every tool call — handle them before any setup (logging,
    // license, daemon), so the fast path stays fast. Reads stdin, writes the
    // decision, exits.
    if let Some(Commands::Hook { name, .. }) = &args.command {
        hook_cmd::run(name);
        return Ok(());
    }

    // Log to stderr so MCP's JSON-RPC on stdout stays clean.
    // Short interactive commands default to WARN — the user expects a clean
    // single-line result, not a tracing stream. Long-running commands keep INFO
    // so operators can see indexer / upload progress.
    let level = if args.verbose {
        Level::DEBUG
    } else if matches!(
        &args.command,
        Some(Commands::Watch { .. })
            | Some(Commands::Mcp { .. })
            | Some(Commands::Serve { .. })
            | Some(Commands::Daemon { .. })
            | Some(Commands::Smelt { .. })
            | Some(Commands::Signal { .. })
            | Some(Commands::Absorb { .. })
            | Some(Commands::Synthesize { .. })
            | Some(Commands::Narrate { .. })
            | Some(Commands::Export { .. })
            | Some(Commands::Import { .. })
    ) {
        Level::INFO
    } else {
        Level::WARN
    };
    // Keep the chosen level globally, but silence tui-markdown/syntect's noisy
    // "Could not find syntax for code block" WARN (fires on every empty-language
    // code fence when the squad TUI renders an agent reply).
    let filter =
        tracing_subscriber::EnvFilter::new(format!("{level},tui_markdown=error,syntect=error"));
    FmtSubscriber::builder()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .compact()
        .init();

    // Version check. Long-lived commands get a non-blocking nudge on stderr so
    // they don't stall MCP/JSON-RPC. Short interactive commands get a synchronous
    // prompt at most once per 24h — answer y to install before continuing.
    match &args.command {
        Some(Commands::Mcp { .. })
        | Some(Commands::Watch { .. })
        | Some(Commands::Serve { .. }) => {
            update_check::spawn_check();
        }
        Some(Commands::Update { .. }) => {}
        _ => {
            update_check::check_and_prompt_sync();
        }
    }

    // Login/Logout/Whoami/Tools/Help/Register/Skills are exempt from the activation
    // gate. `gng mcp register` is also exempt — it's the same operation as
    // `gng register`, just spelled differently. `gng skills sync` just refreshes
    // static asset files, so it runs without an initialized graph too. Owner
    // bypass is an obfuscated env var, intentionally undocumented.
    let mcp_is_register = matches!(
        &args.command,
        Some(Commands::Mcp { path, path_flag, .. })
            if path_flag.as_ref().map(|p| p.as_os_str() == "register").unwrap_or(false)
                || path.as_os_str() == "register"
    );
    let is_gated = !mcp_is_register
        && matches!(
            &args.command,
            Some(Commands::Watch { .. })
                | Some(Commands::Mcp { .. })
                | Some(Commands::Serve { .. })
                | Some(Commands::Init { .. })
                | Some(Commands::Stats { .. })
                | Some(Commands::Analyze { .. })
                | Some(Commands::Narrate { .. })
                | Some(Commands::Diagrams { .. })
                | Some(Commands::Export { .. })
                | Some(Commands::Import { .. })
                | Some(Commands::Install { .. })
                | Some(Commands::Dashboard { .. })
                | Some(Commands::Agent { .. })
                | Some(Commands::Smelt { .. })
                | Some(Commands::Synthesize { .. })
        );
    let owner_bypass = {
        let key: String = obfstr::obfstr!("GL_INTERNAL_BYPASS_Q7F3").into();
        let v = std::env::var(&key).unwrap_or_default();
        matches!(v.as_str(), "1" | "true" | "yes")
    };
    if is_gated && !owner_bypass {
        let cache = license::LicenseCache::load();
        if cache.key.is_empty() {
            eprintln!();
            eprintln!("[ganglia] Activation required");
            eprintln!();
            eprintln!("  1. Sign up (free, 30 seconds):  https://ganglia.dev/signup");
            eprintln!("  2. Copy your key from:          https://ganglia.dev/dashboard");
            eprintln!("  3. Activate this machine:       gng login <your-key>");
            eprintln!();
            std::process::exit(1);
        }
    }

    match &args.command {
        Some(Commands::Watch { path }) => {
            run_watch(&args, path.clone()).await?;
        }
        Some(Commands::Gg { cmd }) => {
            run_gg(cmd).await?;
        }
        Some(Commands::Export { path, output }) => {
            run_export(&args, path.clone(), output.clone()).await?;
        }
        Some(Commands::Import { input, graph_name }) => {
            run_import(&args, input.clone(), graph_name.clone()).await?;
        }
        Some(Commands::Hook { name, .. }) => {
            // Normally handled by the early fast-path above; here for exhaustiveness.
            hook_cmd::run(name);
        }
        Some(Commands::Init {
            path,
            name,
            force,
            backend,
        }) => {
            run_init(
                path.clone(),
                name.clone(),
                *force,
                normalize_backend(backend),
            )
            .await?;
        }
        Some(Commands::Stats { path }) => {
            run_stats(&args, path.clone()).await?;
        }
        Some(Commands::CachePrune { dry_run }) => {
            run_cache_prune(*dry_run)?;
        }
        Some(Commands::Analyze {
            pr,
            path,
            base,
            head,
            format,
            max_callers,
            impact_depth,
        }) => {
            if !*pr {
                anyhow::bail!("gng analyze currently requires --pr (only PR mode is implemented)");
            }
            let base = base.clone().unwrap_or_else(|| default_pr_base(path));
            let format = analyze::OutputFormat::parse(format)?;
            analyze::run(analyze::AnalyzeArgs {
                path: path.clone(),
                base,
                head: head.clone(),
                format,
                max_callers: *max_callers,
                impact_depth: *impact_depth,
                lite: false,
            })
            .await?;
        }
        Some(Commands::Conductor {
            ci,
            daemon,
            suggest,
            plan,
            embed_index,
            decompose,
            agents,
            swarm,
            dry_run,
            run,
            launch,
            backend,
            swarm_merge,
            socket,
            path,
            base,
            head,
            json,
            fail_on,
        }) => {
            if *daemon {
                let sock = socket
                    .clone()
                    .unwrap_or_else(|| conductor::default_socket(path));
                conductor::serve(path.clone(), sock).await?;
                return Ok(());
            }
            if let Some(feature) = suggest {
                let suggestions = conductor::suggest(path, feature, 10).await?;
                if *json {
                    println!("{}", serde_json::to_string_pretty(&suggestions)?);
                } else if suggestions.is_empty() {
                    println!("No suggestions found for: {feature}");
                } else {
                    println!("Where to build \"{feature}\" (best first):");
                    for (i, s) in suggestions.iter().enumerate() {
                        println!(
                            "  {}. {} — {}:{}  ({})",
                            i + 1,
                            s.symbol,
                            s.file,
                            s.line,
                            s.reason
                        );
                    }
                }
                return Ok(());
            }
            if let Some(feature) = plan {
                let out = conductor::plan(path, feature).await?;
                println!("{out}");
                return Ok(());
            }
            if *embed_index {
                let out = conductor::embed_index(path).await?;
                println!("{out}");
                return Ok(());
            }
            if let Some(feature) = decompose {
                let tasks = conductor::decompose(path, feature, (*agents).max(1)).await?;
                if *json {
                    println!("{}", serde_json::to_string_pretty(&tasks)?);
                } else {
                    println!("Swarm plan for \"{feature}\" — {} subtask(s):", tasks.len());
                    for (i, t) in tasks.iter().enumerate() {
                        println!("\n  {}. {}", i + 1, t.title);
                        if !t.description.is_empty() {
                            println!("     {}", t.description);
                        }
                        if !t.symbols.is_empty() {
                            println!("     symbols: {}", t.symbols.join(", "));
                        }
                        if !t.files.is_empty() {
                            println!("     files:   {}", t.files.join(", "));
                        }
                    }
                }
                return Ok(());
            }
            if let Some(feature) = swarm {
                if *run {
                    let out = conductor::swarm_run(
                        path,
                        feature,
                        (*agents).max(1),
                        *launch,
                        backend,
                        "HEAD",
                    )
                    .await?;
                    println!("{out}");
                } else {
                    let _ = dry_run;
                    let plan = conductor::swarm_plan(path, feature, (*agents).max(1)).await?;
                    if *json {
                        println!("{}", serde_json::to_string_pretty(&plan)?);
                    } else {
                        println!("{}", conductor::format_swarm_plan(&plan));
                        println!(
                            "(preview — re-run with --run to create worktrees + claims, add --launch to start agents)"
                        );
                    }
                }
                return Ok(());
            }
            if *swarm_merge {
                let base_ref = match base {
                    Some(b) => b.clone(),
                    None => std::process::Command::new("git")
                        .arg("-C")
                        .arg(path)
                        .args(["rev-parse", "--abbrev-ref", "HEAD"])
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .filter(|b| !b.is_empty() && b != "HEAD")
                        .unwrap_or_else(|| conductor::default_base_branch(path)),
                };
                let fail = match fail_on.to_lowercase().as_str() {
                    "low" => conductor::Severity::Low,
                    "high" => conductor::Severity::High,
                    _ => conductor::Severity::Med,
                };
                let out = conductor::swarm_merge(path, &base_ref, fail, *run).await?;
                println!("{out}");
                return Ok(());
            }
            if !*ci {
                anyhow::bail!(
                    "gng conductor requires --ci <base> <head>, --daemon, --suggest, or --plan"
                );
            }
            let (base, head) = match (base, head) {
                (Some(b), Some(h)) => (b, h),
                _ => anyhow::bail!("--ci requires <base> and <head> refs"),
            };
            let fail_on = match fail_on.to_lowercase().as_str() {
                "low" => conductor::Severity::Low,
                "med" | "medium" => conductor::Severity::Med,
                "high" => conductor::Severity::High,
                other => anyhow::bail!("invalid --fail-on '{other}' (expected low|med|high)"),
            };
            let report = conductor::run_ci(path, base, head).await?;
            println!("{}", conductor::format_report(&report, *json));
            std::process::exit(conductor::ci_exit_code(&report, fail_on));
        }
        Some(Commands::Narrate {
            path,
            from,
            to,
            output,
            per,
            offline,
            max_chapters,
            max_callers,
            impact_depth,
        }) => {
            let mut lic = license::LicenseCache::load();
            if !owner_bypass
                && lic.is_authenticated()
                && (lic.is_free() || lic.needs_revalidation())
            {
                lic.revalidate().await;
            }
            if lic.is_free() && !owner_bypass && crate::license::enforcement_enabled() {
                eprintln!("gng narrate requires Ganglia Pro.");
                eprintln!();
                eprintln!("  Upgrade:       https://ganglia.dev/#pricing");
                eprintln!("  Then activate: gng login <your-key>");
                std::process::exit(1);
            }
            narrate::run(narrate::NarrateArgs {
                path: path.clone(),
                from: from.clone(),
                to: to.clone(),
                output: output.clone(),
                per: per.clone(),
                offline: *offline,
                max_chapters: *max_chapters,
                max_callers: *max_callers,
                impact_depth: *impact_depth,
            })
            .await?;
        }
        Some(Commands::Diagrams { path, no_upload }) => {
            diagrams::run(diagrams::DiagramsArgs {
                quiet: false,
                path: path.clone(),
                no_upload: *no_upload,
            })
            .await?;
        }
        Some(Commands::Serve { path, port }) => {
            run_serve(&args, path.clone(), *port).await?;
        }
        Some(Commands::Recall { cmd }) => {
            recall_cli::run(cmd)?;
        }
        Some(Commands::Remote { cmd }) => {
            // Remote-console (feat/remote-console) variants need async + HTTP.
            // Everything else is the cortex-remote sync dispatch.
            match cmd {
                signal_cli::RemoteCmd::Enable { yes, read_only } => {
                    remote::enroll::run_enable(*yes, *read_only).await?;
                }
                signal_cli::RemoteCmd::Disable => {
                    remote::enroll::run_disable().await?;
                }
                signal_cli::RemoteCmd::Status => {
                    remote::enroll::run_status()?;
                }
                _ => signal_cli::run_remote(cmd)?,
            }
        }
        Some(Commands::Signal(args)) => {
            signal_cli::run_signal(args)?;
        }
        Some(Commands::Absorb(args)) => {
            signal_cli::run_absorb(args)?;
        }
        Some(Commands::Pulse) => {
            signal_cli::run_pulse()?;
        }
        Some(Commands::MemoryServer {
            bind,
            port,
            token,
            backend,
        }) => {
            // CLI flag wins; env var is a fallback so `systemd` units can
            // pin a token without exposing it on the command line.
            let resolved_token = token
                .clone()
                .or_else(|| std::env::var("GL_MEMOS_SERVER_TOKEN").ok())
                .filter(|s| !s.trim().is_empty());
            let backend = memory_server::Backend::parse(backend)?;
            memory_server::serve(bind, *port, resolved_token, backend).await?;
        }
        Some(Commands::Mcp {
            path,
            path_flag,
            compress,
            no_watch,
            supervised,
        }) => {
            // `gng mcp register` is sugar for `gng register` — re-wires
            // ~/.claude.json without launching the server. Catch the magic
            // "register" path before falling through to the run path.
            // `gng mcp self-test` is the disconnect-detection probe wired
            // into the SessionStart hook (see .claude/settings.json) —
            // exits non-zero when something would block the real MCP from
            // starting, so the hook can surface the failure before any
            // code_* call drifts to a built-in fallback.
            let resolved = path_flag.clone().unwrap_or_else(|| path.clone());
            match resolved.as_os_str().to_str() {
                Some("register") => run_register(),
                Some("self-test") => run_mcp_self_test(),
                _ => run_mcp(&args, resolved, compress.clone(), *no_watch, *supervised).await?,
            }
        }
        Some(Commands::Daemon {
            action,
            path,
            no_watch,
        }) => {
            #[cfg(unix)]
            {
                let resolved = path.canonicalize().unwrap_or_else(|_| path.clone());
                run_daemon_cmd(&args, action.as_str(), resolved, *no_watch).await?;
            }
            #[cfg(not(unix))]
            {
                let _ = (action, path, no_watch);
                eprintln!("Daemon mode is not supported on Windows.");
            }
        }
        Some(Commands::Install {
            global,
            redis_port,
            compress,
        }) => {
            run_install(*global, *redis_port, compress.clone()).await?;
        }
        Some(Commands::Uninstall { global }) => {
            run_uninstall(*global).await?;
        }
        Some(Commands::Doctor { path }) => {
            std::process::exit(doctor::run(path));
        }
        Some(Commands::Register) => {
            run_register();
        }
        Some(Commands::Skills { cmd }) => {
            let SkillsCmd::Sync { path, force } = cmd;
            run_skills_sync(path.clone(), *force);
        }
        Some(Commands::List) => {
            run_list().await?;
        }
        Some(Commands::Dashboard { project, port }) => {
            run_dashboard(&args, project.clone(), *port).await?;
        }
        Some(Commands::Forget { project }) => {
            run_forget(project.clone()).await?;
        }
        Some(Commands::Agent { action }) => {
            run_agent(action).await?;
        }
        Some(Commands::Tools) => {
            print_tools();
        }
        Some(Commands::Prompt { cmd }) => {
            run_prompt_cli(cmd.clone()).await?;
        }
        Some(Commands::Intent {
            prompt,
            hint,
            enforce,
            exec,
            threshold,
            scope,
        }) => {
            // Subcommand-style forms first: hook management.
            match prompt.as_str() {
                "install-hook" | "hook" | "install" => {
                    intent::install_user_prompt_hook(scope)?;
                    return Ok(());
                }
                "uninstall-hook" | "remove-hook" => {
                    intent::uninstall_user_prompt_hook(scope)?;
                    return Ok(());
                }
                _ => {}
            }
            // "-" → read prompt from stdin so callers can pipe long inputs.
            let resolved = if prompt == "-" {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
                buf
            } else {
                prompt.clone()
            };
            let classified = intent::classify(&resolved);

            // Phase 3: pre-flight execution. Only fires when:
            //   - --exec was passed
            //   - classifier produced a high-confidence intent (>= threshold)
            //   - the recommended tool is in the safe-preflight allowlist
            //   - opening the store + running the tool succeeds within 2 s
            // Any failure path falls back to the same output as --enforce.
            if *exec {
                let exec_result = (async {
                    let it = classified.as_ref()?;
                    if it.confidence < *threshold {
                        return None;
                    }
                    if !intent::is_safe_for_preflight(&it.tool) {
                        return None;
                    }
                    // Open the project store cheaply. If it fails (no graph
                    // indexed, lock contention) we silently fall back.
                    let cwd = std::env::current_dir().ok()?;
                    let project_root = watcher::find_project_root(&cwd).unwrap_or(cwd);
                    let cfg = config::Config {
                        watch_path: project_root.clone(),
                        redis_host: args.redis_host.clone(),
                        redis_port: args.redis_port,
                        graph_name: args
                            .graph_name
                            .clone()
                            .unwrap_or_else(|| "code_graph".to_string()),
                        flush_interval_ms: 100,
                        exclude_patterns: Vec::new(),
                    };
                    let project_config = project::ProjectConfig::load_or_create(&project_root)
                        .await
                        .ok()?;
                    let store = tokio::time::timeout(
                        std::time::Duration::from_millis(800),
                        backend::open_store(&project_config.backend, &project_root, &cfg),
                    )
                    .await
                    .ok()?
                    .ok()?;
                    let server = std::sync::Arc::new(mcp::McpServer::new(store, project_root));
                    let output = tokio::time::timeout(
                        std::time::Duration::from_millis(2000),
                        server.exec_safe_tool(&it.tool, &it.params),
                    )
                    .await
                    .ok()?
                    .ok()?;
                    Some(intent::format_exec_result(it, &output))
                })
                .await;
                if let Some(out) = exec_result {
                    println!("{}", out);
                    return Ok(());
                }
                // Fall through to enforce-style output on any pre-flight miss.
            }

            // Decide output format:
            // - --hint → always soft hint
            // - --enforce (or --exec fallback) → directive on high-confidence,
            //   hint below threshold
            // - neither → raw JSON (machine-readable default)
            if *hint || *enforce || *exec {
                let mode = if *enforce || *exec {
                    intent::RouteMode::Enforce
                } else {
                    intent::RouteMode::Hint
                };
                if let Some(out) = intent::route(classified.as_ref(), mode, *threshold) {
                    println!("{}", out);
                }
            } else {
                match classified {
                    Some(it) => println!("{}", serde_json::to_string(&it)?),
                    None => println!("null"),
                }
            }
        }
        Some(Commands::Login {
            key_positional,
            key,
            no_browser,
        }) => {
            // Either form works — positional takes precedence if both passed.
            let resolved_key = key_positional.clone().or_else(|| key.clone());
            run_login(resolved_key, *no_browser).await?;
        }
        Some(Commands::Logout) => {
            run_logout()?;
        }
        Some(Commands::Whoami) => {
            run_whoami().await;
        }
        Some(Commands::Usage { tools }) => {
            if *tools {
                run_tool_usage();
            } else {
                run_usage().await?;
            }
        }
        Some(Commands::Tokens { input, toon, model }) => {
            run_tokens(input.clone(), *toon, model.clone())?;
        }
        Some(Commands::Smelt {
            input,
            min_confidence,
            prune,
            stats,
            days,
        }) => {
            run_smelt(&args, input.clone(), *min_confidence, *prune, *stats, *days).await?;
        }
        Some(Commands::Kill { path, all }) => {
            run_kill(path.clone(), *all).await?;
        }
        Some(Commands::Compress { input, mode, stats }) => {
            run_compress(input.clone(), mode.clone(), *stats)?;
        }
        Some(Commands::Update { yes }) => {
            update::run(*yes)?;
        }
        Some(Commands::Guard { off, status }) => {
            let project_root = std::env::current_dir()?;
            guard::run(*off, *status, &project_root)?;
        }
        Some(Commands::Hooks { off, status }) => {
            hooks::run(*off, *status)?;
        }
        Some(Commands::Squad { cmd }) => {
            conductor::squad::run(
                cmd.clone()
                    .unwrap_or(conductor::squad::SquadCmd::Ls { json: false }),
                &std::env::current_dir()?,
            )
            .await?;
        }
        Some(Commands::Plan { action }) => {
            run_plan_cmd(action)?;
        }
        Some(Commands::Checkpoint { action, path }) => {
            run_checkpoint(action.as_str(), path)?;
        }
        Some(Commands::Synthesize {
            path,
            all,
            dirty: _,
            level,
        }) => {
            run_synthesize(path.clone(), *all, level.clone()).await?;
        }
        None => {
            // If no subcommand but --path is provided, run watch
            if let Some(ref path) = args.path {
                run_watch(&args, path.clone()).await?;
            } else {
                print_command_overview();
                println!();
                {
                    let here =
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                    if project_is_initialized(&here) {
                        println!("Project: Ganglia-enabled here — code graph + tools are on.");
                    } else {
                        println!(
                            "Project: not set up here. Run `gng init` to turn on the code graph"
                        );
                        println!("         + MCP tools for your AI client (this folder only).");
                    }
                    println!();
                }
                let cache = license::LicenseCache::load();
                if cache.key.is_empty() {
                    println!("Auth: not logged in  —  run 'gng login <key>'");
                } else {
                    let tier_label = match cache.tier {
                        license::Tier::Free => "free",
                        license::Tier::Pro => "pro",
                        license::Tier::Team => "team",
                    };
                    let who = if cache.email.is_empty() {
                        "—".to_string()
                    } else {
                        cache.email.clone()
                    };
                    println!("Auth: {} · {} tier", who, tier_label);
                }
            }
        }
    }

    Ok(())
}

/// Map internal backend id → user-facing label.
fn display_backend(b: &str) -> &'static str {
    match b {
        "falkor" => "shared",
        _ => "local",
    }
}

fn normalize_backend(b: &str) -> String {
    match b {
        "local" | "embedded" => "cozo".to_string(),
        "shared" | "server" => "falkor".to_string(),
        other => other.to_string(),
    }
}

/// Default base for `gng analyze --pr` when `--base` is not provided.
/// Prefers `origin/main`, falls back to `origin/master`, then `HEAD~1`.
fn default_pr_base(path: &std::path::Path) -> String {
    for candidate in ["origin/main", "origin/master"] {
        let ok = std::process::Command::new("git")
            .args(["rev-parse", "--verify", candidate])
            .current_dir(path)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return candidate.to_string();
        }
    }
    "HEAD~1".to_string()
}

async fn run_watch(args: &Args, path: PathBuf) -> Result<()> {
    // If the MCP server is already running for this project it has its own
    // internal watcher — running gng watch on top would double-write the store.
    let mcp_sock = daemon::socket_path(&path);
    if daemon::is_alive(&mcp_sock) {
        eprintln!(
            "gng mcp is already running for this project and handles indexing automatically."
        );
        eprintln!("No need to run gng watch separately.");
        return Ok(());
    }

    // Pidfile guard — prevent two gng watch processes on the same project.
    let gng_dir = path.join(".gng");
    let _ = std::fs::create_dir_all(&gng_dir);
    let pid_path = gng_dir.join("watch.pid");
    if let Ok(contents) = std::fs::read_to_string(&pid_path)
        && let Ok(pid) = contents.trim().parse::<u32>()
    {
        // Check if the process is still alive
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if alive {
            eprintln!(
                "gng watch is already running for this project (pid {}).",
                pid
            );
            eprintln!("Run 'gng kill -p .' to stop it first.");
            return Ok(());
        }
        // Stale pidfile — clean up
        let _ = std::fs::remove_file(&pid_path);
    }
    // Write our own pid
    let _ = std::fs::write(&pid_path, std::process::id().to_string());

    // Load or create project config
    let project_config = project::ProjectConfig::load_or_create(&path).await?;

    // Environment variable overrides (FALKORDB_* or REDIS_*)
    let redis_host = std::env::var("FALKORDB_HOST")
        .or_else(|_| std::env::var("REDIS_HOST"))
        .unwrap_or_else(|_| project_config.redis_host.clone());

    let redis_port = std::env::var("FALKORDB_PORT")
        .or_else(|_| std::env::var("REDIS_PORT"))
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(project_config.redis_port);

    let graph_name = args
        .graph_name
        .clone()
        .unwrap_or(project_config.graph_name.clone());

    info!("Graph watcher starting...");
    info!("Project: {}", project_config.name);
    info!("Watching: {:?}", path);
    info!("Backend: {}", display_backend(&project_config.backend));
    if project_config.backend == "falkor" {
        info!(
            "Graph service: {}:{}/{}",
            redis_host, redis_port, graph_name
        );
    } else {
        info!("Graph file: {}", path.join(".gng").display());
    }

    // Register project in global registry
    let mut registry = project::ProjectRegistry::load().await.unwrap_or_default();
    registry
        .register(
            project_config.name.clone(),
            path.clone(),
            graph_name.clone(),
            redis_port,
            None,
            None,
        )
        .await?;

    let config = config::Config {
        watch_path: path.clone(),
        redis_host,
        redis_port,
        graph_name,
        flush_interval_ms: args.flush_interval_ms,
        exclude_patterns: project_config.exclude_paths.clone(),
    };

    let store = backend::open_store(&project_config.backend, &path, &config).await?;
    let parser = parser::CodeParser::new();
    let graph_builder = graph::GraphBuilder::new();

    // Spawn the dispatch watcher alongside the file indexer.
    dispatch_watcher::spawn(path.clone());

    // Spawn the diagrams auto-render task. Fires every 5 minutes; only
    // actually uploads when the graph_version has changed since the last
    // run, so a quiet project never spams the API. First check happens
    // after the warmup delay so the initial index has a chance to finish.
    // The upload step is gated on the user's init-time opt-in
    // (project.diagrams_auto_upload). Re-read on every tick so a flip via
    // editing .gng/project.json takes effect without restarting the watcher.
    let auto_render_path = path.clone();
    let auto_render_warmup = std::time::Duration::from_secs(60);
    let auto_render_interval = std::time::Duration::from_secs(300);
    tokio::spawn(async move {
        tokio::time::sleep(auto_render_warmup).await;
        let mut last_version: Option<String> = None;
        loop {
            // Compute graph_version cheaply (git short-sha or ts fallback)
            // BEFORE running the full diagram render — we skip the render
            // entirely if nothing changed.
            let v = diagrams::current_graph_version(&auto_render_path);
            if Some(&v) != last_version.as_ref() {
                let upload = match project::ProjectConfig::load_or_create(&auto_render_path).await {
                    Ok(cfg) => cfg.diagrams_auto_upload.unwrap_or(false),
                    Err(_) => false,
                };
                if let Err(e) = diagrams::run(diagrams::DiagramsArgs {
                    path: auto_render_path.clone(),
                    no_upload: !upload,
                    quiet: true,
                })
                .await
                {
                    tracing::debug!("diagrams auto-render skipped: {e}");
                } else {
                    last_version = Some(v);
                }
            }
            tokio::time::sleep(auto_render_interval).await;
        }
    });

    // Watchdog: exit if MCP server starts while we're running (it has its own
    // internal watcher — running both would double-write the store).
    let mcp_sock_watch = mcp_sock.clone();
    let mcp_watchdog = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            if daemon::is_alive(&mcp_sock_watch) {
                eprintln!(
                    "gng mcp started for this project — it handles indexing now. Stopping gng watch."
                );
                std::process::exit(0);
            }
        }
    });

    // Watchdog: exit when reparented to init (parent process died).
    // Covers the case where the terminal or calling process exits.
    let parent_watchdog = tokio::spawn(async move {
        #[cfg(target_os = "linux")]
        {
            let initial_ppid = {
                let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
                status
                    .lines()
                    .find(|l| l.starts_with("PPid:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(1)
            };
            if initial_ppid != 1 {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
                    let ppid = status
                        .lines()
                        .find(|l| l.starts_with("PPid:"))
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(0);
                    if ppid == 1 {
                        eprintln!("Parent process exited — stopping gng watch.");
                        std::process::exit(0);
                    }
                }
            }
        }
        std::future::pending::<()>().await
    });

    tokio::select! {
        r = watcher::run(config, store, parser, graph_builder) => { r?; }
        _ = mcp_watchdog => {}
        _ = parent_watchdog => {}
    }

    let _ = std::fs::remove_file(&pid_path);
    Ok(())
}

/// Write a book's raw notes markdown to `path` for `gg book --export`. Pure
/// I/O, factored out of the CLI match arm so it's unit-testable without a
/// repo/CLI harness. `notes` is already valid markdown (book::assemble's
/// output, or hand-typed notes) — no re-rendering needed.
fn export_book_to_path(path: &std::path::Path, notes: &str) -> Result<()> {
    std::fs::write(path, notes)?;
    Ok(())
}

async fn run_gg(cmd: &GgCmd) -> Result<()> {
    if !ganglion::ganglion_enabled() {
        println!("Ganglion is disabled — set GL_GANGLION=1 to enable.");
        return Ok(());
    }
    let repo = std::env::current_dir()?;
    let now = ganglion::now_iso();
    let out = match cmd {
        GgCmd::Save {
            name,
            include_file,
            exclude_symbol,
            intent,
            notes,
            notes_file,
        } => {
            let notes_resolved = match notes_file {
                Some(path) => Some(std::fs::read_to_string(path)?),
                None => notes.clone(),
            };
            match ganglion::create_provider_or_note() {
                Some(p) => ganglion::capture::capture(
                    &repo,
                    name.clone(),
                    None,
                    p.as_ref(),
                    &now,
                    include_file.clone(),
                    exclude_symbol.clone(),
                    intent.clone(),
                    notes_resolved,
                )
                .await
                .map(|g| format!("Saved `{}` ({}). {}", g.name, g.id, g.summary)),
                None => Err(anyhow::anyhow!(
                    "no LLM provider — set GL_TEXT_PROVIDER for the summary"
                )),
            }
        }
        GgCmd::Log {
            query,
            json,
            verbose,
        } => ganglion::ops_log(&repo, query.clone(), *json, *verbose),
        GgCmd::Show { name } => {
            let gs = ganglion::timeline(ganglion::read_all(&repo)?);
            match gs
                .iter()
                .find(|x| x.name == *name || x.id == *name || x.id.starts_with(name.as_str()))
            {
                Some(g) => {
                    let mut s = String::new();
                    s.push_str(&format!("Feature: {} ({})\n", g.name, g.id));
                    let short = &g.head_ref[..7.min(g.head_ref.len())];
                    s.push_str(&format!("Branch:  {} -> {}\n", g.branch, short));
                    s.push_str(&format!("State:   {:?}\n", g.state));
                    if !g.include_files.is_empty() {
                        s.push_str(&format!(
                            "Files:   {} (selected)\n",
                            g.include_files.join(", ")
                        ));
                    }
                    s.push_str(&format!("Symbols: {} symbol(s)\n", g.symbols.len()));
                    if let Some(i) = &g.intent {
                        s.push_str(&format!("Intent:  {i}\n"));
                    }
                    if let Some(n) = &g.notes {
                        let book = ganglion::book::parse(n);
                        if !book.chapters.is_empty() {
                            if !book.preface.is_empty() {
                                s.push_str(&format!("\nWhy:\n{}\n", book.preface));
                            }
                            s.push_str(&format!("\nBook ({} chapters):\n", book.chapters.len()));
                            s.push_str(&ganglion::book::render_chapters(&book.chapters));
                        } else {
                            s.push_str(&format!("\nNotes:\n{n}\n"));
                        }
                    }
                    Ok(s)
                }
                None => Err(anyhow::anyhow!("no Ganglion `{name}` (see: gng gg log)")),
            }
        }
        GgCmd::Book {
            name,
            export,
            no_pager,
        } => {
            let gs = ganglion::timeline(ganglion::read_all(&repo)?);
            let g = gs
                .iter()
                .find(|x| x.name == *name || x.id == *name || x.id.starts_with(name.as_str()))
                .ok_or_else(|| anyhow::anyhow!("no Ganglion `{name}` (see: gng gg log)"))?;

            match (&g.notes, export) {
                (None, Some(_)) => Err(anyhow::anyhow!("no notes for `{name}`, nothing to export")),
                (None, None) => Ok(format!("no notes for `{name}`")),
                (Some(notes), Some(path)) => {
                    export_book_to_path(path, notes)?;
                    Ok(format!("Exported book to {}", path.display()))
                }
                (Some(notes), None) => {
                    let book = ganglion::book::parse(notes);
                    if book.chapters.is_empty() && book.preface.is_empty() {
                        // Hand-typed notes that don't parse as a book: raw fallback,
                        // same as `gg show` does today.
                        Ok(notes.clone())
                    } else {
                        let width = ganglion::book_pager::terminal_width();
                        let lines = ganglion::book_render::render_lines(&book, width);
                        ganglion::book_pager::run(&lines.join("\n"), *no_pager)?;
                        return Ok(());
                    }
                }
            }
        }
        GgCmd::Rollback { name, apply } => ganglion::ops::rollback(&repo, name, *apply).await,
        GgCmd::Pull { target, apply } => ganglion::ops::pull(&repo, target, *apply).await,
        GgCmd::Push { name, file } => ganglion::ops::push(&repo, name, file.clone()).await,
        GgCmd::Remote { cmd } => match cmd {
            GgRemoteCmd::Add { url } => ganglion::remote::remote_add(&repo, url),
            GgRemoteCmd::Push { name, force } => ganglion::remote::remote_push(&repo, name, *force),
            GgRemoteCmd::Pull { name } => ganglion::remote::remote_pull(&repo, name),
            GgRemoteCmd::Search { query, json } => {
                ganglion::remote::remote_search(&repo, query.clone(), *json)
            }
            GgRemoteCmd::List { json } => ganglion::remote::remote_list(&repo, *json),
        },
        GgCmd::Chapter { text, tag, sub } => {
            let session_id = ganglion::journal::read_session_ptr(&repo)
                .map(|p| p.session_id)
                .unwrap_or_else(|| "default".to_string());
            // empty/whitespace-only string means "no sub-feature", same as omitting the flag
            let sub = sub.clone().filter(|s| !s.trim().is_empty());
            ganglion::journal::append_chapter(&repo, &session_id, text, tag.clone(), sub, &now)?;
            Ok("chapter recorded".to_string())
        }
        GgCmd::Watch { cmd } => match cmd {
            GgWatchCmd::Install { scope } => {
                ganglion::hook::install_book_hooks(scope)?;
                Ok("book hooks installed".to_string())
            }
            GgWatchCmd::Uninstall { scope } => {
                let changed = ganglion::hook::uninstall_book_hooks(scope)?;
                Ok(if changed {
                    "book hooks removed".to_string()
                } else {
                    "no book hooks found".to_string()
                })
            }
        },
        GgCmd::Recall { query, limit, json } => ganglion::recall::recall(&repo, query, *limit)
            .map(|hits| ganglion::recall::render(&hits, *json)),
        GgCmd::SessionPointer => {
            let mut buf = String::new();
            use std::io::Read;
            let _ = std::io::stdin().read_to_string(&mut buf);
            let v: serde_json::Value =
                serde_json::from_str(&buf).unwrap_or(serde_json::Value::Null);
            let sid = v
                .get("session_id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let tp = v
                .get("transcript_path")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if !sid.is_empty() {
                let _ = ganglion::journal::write_session_ptr(
                    &repo,
                    &ganglion::journal::SessionPtr {
                        session_id: sid,
                        transcript_path: tp,
                    },
                );
            }
            Ok(String::new())
        }
        GgCmd::AutoCapture => {
            let mut buf = String::new();
            use std::io::Read;
            let _ = std::io::stdin().read_to_string(&mut buf);
            let payload = ganglion::autocapture::parse_stop_payload(&buf);
            Ok(match ganglion::create_provider_or_note() {
                Some(p) => {
                    match ganglion::autocapture::auto_capture(&repo, &payload, p.as_ref(), &now)
                        .await
                    {
                        Ok(Some(g)) => format!("captured book for `{}` ({})", g.name, g.id),
                        Ok(None) => String::new(), // gated out — silent
                        Err(e) => {
                            eprintln!("gg auto-capture: {e}");
                            String::new()
                        }
                    }
                }
                None => String::new(), // no provider — silent, never break session
            })
        }
        GgCmd::StripMarkers { range, apply } => {
            if range.is_some() {
                eprintln!(
                    "gg strip-markers: --range is ignored — strip-markers always scans the working tree"
                );
            }
            let hits = ganglion::markers::strip_markers(&repo, *apply);
            if hits.is_empty() {
                Ok("no inline markers found in the working tree".to_string())
            } else {
                let mut s = String::new();
                for h in &hits {
                    s.push_str(&format!("{}:{}: {}\n", h.file, h.line, h.text));
                }
                if *apply {
                    s.push_str(&format!(
                        "\nstripped {} marker line(s) — uncommitted, review with `git diff`\n",
                        hits.len()
                    ));
                } else {
                    s.push_str(&format!(
                        "\n{} marker(s) found (dry run — pass --apply to rewrite)\n",
                        hits.len()
                    ));
                }
                Ok(s.trim_end().to_string())
            }
        }
    }?;
    println!("{out}");
    Ok(())
}

async fn run_export(_args: &Args, path: PathBuf, output: Option<PathBuf>) -> Result<()> {
    let project_config = project::ProjectConfig::load_or_create(&path).await?;
    let graph_name = project_config.graph_name.clone();

    let output_path =
        output.unwrap_or_else(|| path.join(format!("{}_graph.json", project_config.name)));

    info!("Exporting graph '{}' to {:?}", graph_name, output_path);

    if project_config.backend == "cozo" {
        // Use Store dispatch for cozo: query nodes/edges and write JSON manually
        let config = config::Config {
            watch_path: path.clone(),
            redis_host: project_config.redis_host.clone(),
            redis_port: project_config.redis_port,
            graph_name: graph_name.clone(),
            flush_interval_ms: 100,
            exclude_patterns: project_config.exclude_paths.clone(),
        };
        // Read-only open: never run the destructive schema migration. A newer
        // export binary opening a DB an older daemon populated must read the
        // existing graph, not drop it and emit an empty file.
        let store = backend::open_store_read_only("cozo", &path, &config).await?;

        let nodes = store.query_all_nodes().await?;
        let edges = store.query_all_edges().await?;
        let stats = store.get_stats().await?;
        let docs = store.doc_export_all().await.unwrap_or_default();
        let diagrams =
            diagrams::render_views_from_graph(&nodes, &edges, &path, &project_config.exclude_paths);

        let export_json = serde_json::json!({
            "version": "1.1",
            "project_name": project_config.name,
            "graph_name": graph_name,
            "backend": "cozo",
            "exported_at": chrono::Utc::now().to_rfc3339(),
            "stats": {
                "total_nodes": stats.nodes,
                "total_edges": stats.edges,
                "total_docs": docs.len(),
                "total_diagrams": diagrams.len(),
            },
            "nodes": nodes.iter().map(|(id, name, nt, fp, sl, el)| serde_json::json!({
                "id": id, "name": name, "node_type": nt,
                "file_path": fp, "start_line": sl, "end_line": el
            })).collect::<Vec<_>>(),
            "edges": edges.iter().map(|(s, t, r, cl)| serde_json::json!({
                "source_id": s, "target_id": t, "relation_type": r, "call_line": cl
            })).collect::<Vec<_>>(),
            "docs": docs.iter().map(|(doc_id, source_file, title, chunks)| serde_json::json!({
                "doc_id": doc_id,
                "source_file": source_file,
                "title": title,
                "chunks": chunks.iter().map(|(idx, heading, text, tokens, ctype)| serde_json::json!({
                    "chunk_index": idx, "heading": heading, "text": text,
                    "token_count": tokens, "chunk_type": ctype
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "diagrams": diagrams.iter().map(|(view, mermaid)| serde_json::json!({
                "view": view, "mermaid": mermaid
            })).collect::<Vec<_>>(),
        });

        let json_str = serde_json::to_string_pretty(&export_json)?;
        tokio::fs::write(&output_path, json_str).await?;
        println!("Graph exported to: {:?}", output_path);
        return Ok(());
    }

    // FalkorDB path
    let client = redis::Client::open(format!(
        "redis://{}:{}",
        project_config.redis_host, project_config.redis_port
    ))?;
    let mut conn = ConnectionManager::new(client).await?;

    export::export_graph(&mut conn, &graph_name, &project_config.name, &output_path).await?;

    println!("Graph exported to: {:?}", output_path);

    Ok(())
}

async fn run_import(args: &Args, input: PathBuf, graph_name: Option<String>) -> Result<()> {
    info!("Importing graph from {:?}", input);

    let client = redis::Client::open(format!("redis://{}:{}", args.redis_host, args.redis_port))?;
    let mut conn = ConnectionManager::new(client).await?;

    // Read the file to get the graph name if not specified
    let content = tokio::fs::read_to_string(&input).await?;
    let export: export::GraphExport = serde_json::from_str(&content)?;

    let target_graph = graph_name.unwrap_or(export.graph_name.clone());

    export::import_graph(&mut conn, &target_graph, &input).await?;

    println!("Graph imported to: {}", target_graph);

    Ok(())
}

/// Render a prompt component (or list available ones) from the CLI.
/// Boots a one-shot McpServer over the project's existing graph store and
/// pipes the result to stdout. No watcher, no daemon — read-only call.
async fn run_prompt_cli(cmd: PromptCmd) -> Result<()> {
    match cmd {
        PromptCmd::List => {
            for c in prompt_components::library() {
                println!("{:24}  {}", c.name, c.description);
            }
            Ok(())
        }
        PromptCmd::Run { name, target, path } => {
            let resolved = path.canonicalize().unwrap_or(path.clone());
            let project_config = project::ProjectConfig::load_or_create(&resolved).await?;
            let config = config::Config {
                watch_path: resolved.clone(),
                redis_host: project_config.redis_host.clone(),
                redis_port: project_config.redis_port,
                graph_name: project_config.graph_name.clone(),
                flush_interval_ms: 100,
                exclude_patterns: project_config.exclude_paths.clone(),
            };
            let store = backend::open_store(&project_config.backend, &resolved, &config).await?;
            let server = std::sync::Arc::new(mcp::McpServer::new(store, resolved));
            // init_cache makes signature/code lookups fast — non-fatal on failure.
            if let Err(e) = server.init_cache().await {
                eprintln!("warning: cache init failed: {e}");
            }
            match server.cli_render_prompt(&name, &target).await {
                Ok(out) => {
                    print!("{out}");
                    Ok(())
                }
                Err(e) => anyhow::bail!("{e}"),
            }
        }
    }
}

// Must be a string the template below actually contains. It previously named a
// heading that no longer exists, so the "already up to date" check never matched
// and every `gng init` prepended another full copy — four had stacked up in one
// project (47KB of CLAUDE.md, six copies loaded per session across scopes).
const CODE_GRAPH_MARKER: &str = "# Ganglia — Code Graph MCP";

/// Detect whether the repo already pushes diagrams via the gng-action GitHub
/// workflow. We grep `.github/workflows/*.yml` for the action reference. When
/// CI is the canonical pusher, the local watcher should stay quiet — running
/// both means the dev workstation and CI fight over which version is "latest"
/// in the upload history.
fn detect_gng_action_workflow(repo_root: &std::path::Path) -> bool {
    let dir = repo_root.join(".github").join("workflows");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
        if !matches!(ext, "yml" | "yaml") {
            continue;
        }
        let Ok(body) = std::fs::read_to_string(&p) else {
            continue;
        };
        if body.contains("ganglia-tools/gng-action") {
            return true;
        }
    }
    false
}

/// Resolve the diagrams_auto_upload setting at init time. CI workflow takes
/// precedence — if `.github/workflows/*.yml` already pushes diagrams via the
/// gng-action, we skip the prompt and disable the local watcher's upload so
/// the two pushers don't fight over "latest". Otherwise fall through to the
/// interactive prompt (or `None` in non-TTY runs).
fn decide_diagrams_auto_upload(repo_root: &std::path::Path) -> Option<bool> {
    // Feature flag (hidden by default): the diagrams auto-upload prompt only
    // appears when GL_DIAGRAMS_UPLOAD is set to a truthy value. When unset we
    // skip the prompt entirely and leave upload off — identical to the
    // non-interactive/CI path (config stays None -> unwrap_or(false)).
    if !diagrams_upload_prompt_enabled() {
        return None;
    }
    if detect_gng_action_workflow(repo_root) {
        println!(
            "  CI workflow detected (ganglia-tools/gng-action) — diagrams \
             will be pushed from GitHub Actions, local watcher will not upload."
        );
        return Some(false);
    }
    prompt_diagrams_auto_upload()
}

/// Feature flag for the diagrams auto-upload prompt. Hidden by default; set
/// `GL_DIAGRAMS_UPLOAD=1` (or `true`/`yes`/`on`) to surface the one-time
/// opt-in prompt during `gng init`. Left off for now until the dashboard
/// diagrams view is ready for general use.
fn diagrams_upload_prompt_enabled() -> bool {
    matches!(
        std::env::var("GL_DIAGRAMS_UPLOAD")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

/// One-time prompt during `gng init` to decide whether rendered diagrams get
/// pushed to ganglia.dev on every graph change. Returns `None` when stdin is
/// not a TTY so CI runs stay silent and opt-out. Default is No so a bare
/// Enter does NOT enroll the user — the opt-in stays a deliberate yes.
fn prompt_diagrams_auto_upload() -> Option<bool> {
    use std::io::{self, IsTerminal, Write};
    if !io::stdin().is_terminal() {
        return None;
    }
    print!(
        "  Push code diagrams to ganglia.dev on every change? \
         (view at https://ganglia.dev/dashboard/diagrams) [y/N]: "
    );
    let _ = io::stdout().flush();
    let mut buf = String::new();
    if io::stdin().read_line(&mut buf).is_err() {
        return Some(false);
    }
    let trimmed = buf.trim().to_ascii_lowercase();
    if trimmed.starts_with('y') {
        Some(true)
    } else {
        Some(false)
    }
}

/// The `ganglia` server entry `gng init` writes into a project's `.mcp.json`.
///
/// Both the create-fresh and merge-into-existing paths go through here so the two
/// can't drift. The shape is deliberately *portable*:
/// - `command: "gng"` resolves off PATH, not a machine-specific install prefix.
/// - `args: ["mcp", "."]` is CWD-relative (the `gng mcp` default). A project-scoped
///   MCP server is launched with cwd = the workspace root, so `.` follows whichever
///   checkout is open. That makes `.mcp.json` safe to commit and correct in every
///   git worktree and on every teammate's machine; an absolute path pins the file
///   to one clone and silently points other worktrees at the wrong graph.
fn ganglia_mcp_entry() -> serde_json::Value {
    serde_json::json!({
        "command": "gng",
        "args": ["mcp", "."]
    })
}

/// True when `.mcp.json` content registers the ganglia MCP server — the signal
/// that `gng init` has run in a project. Init-gating: gng's tools + hooks only
/// activate where this holds.
fn mcp_json_registers_ganglia(mcp_json: &str) -> bool {
    mcp_json.contains("\"ganglia\"")
}

/// Whether `gng init` has set up the given project directory (project `.mcp.json`
/// registers ganglia). Used for the "not set up here — run `gng init`" hint.
fn project_is_initialized(dir: &std::path::Path) -> bool {
    std::fs::read_to_string(dir.join(".mcp.json"))
        .map(|s| mcp_json_registers_ganglia(&s))
        .unwrap_or(false)
}

async fn run_init(path: PathBuf, name: Option<String>, force: bool, backend: String) -> Result<()> {
    // Warn early if not logged in — init still works but memory features won't
    {
        let cache = license::LicenseCache::load();
        if cache.key.is_empty() {
            eprintln!("  Not logged in. Sign up at https://ganglia.dev/signup then run: gng login");
            eprintln!();
        }
    }

    // Validate backend choice
    if backend != "cozo" && backend != "falkor" {
        anyhow::bail!(
            "Invalid backend '{}'. Use 'local' (default, embedded) or 'shared' (server-backed).",
            backend
        );
    }

    // Resolve path to get actual folder name (handles "." -> "/actual/path")
    let resolved_path = path.canonicalize().unwrap_or(path.clone());

    let project_name = name.unwrap_or_else(|| {
        resolved_path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty() && *n != ".")
            .unwrap_or("project")
            .to_string()
    });

    if project_name == "project" {
        eprintln!("  Warning: could not detect project name — using 'project'");
        eprintln!("           Pass --name to set it: gng init . --name my-project");
    }

    let graph_name = format!(
        "{}_code",
        project_name.replace(['-', ' ', '.'], "_").to_lowercase()
    );

    let mut config = project::ProjectConfig {
        name: project_name.clone(),
        graph_name: graph_name.clone(),
        backend: backend.clone(),
        ..Default::default()
    };

    // Decide diagrams upload behavior. CI workflow (.github/workflows/*.yml
    // referencing ganglia-tools/gng-action) wins: we skip the prompt and
    // leave the local watcher quiet so the action is the canonical pusher.
    // Otherwise an interactive prompt with [y/N] default — bare Enter is No.
    // Non-TTY (CI, scripts) returns None so automation stays opt-out.
    config.diagrams_auto_upload = decide_diagrams_auto_upload(&path);

    config.save(&path).await?;

    // Register project in global registry
    let mut registry = project::ProjectRegistry::load().await.unwrap_or_default();
    registry
        .register(
            project_name.clone(),
            path.clone(),
            graph_name.clone(),
            6381,
            None,
            None,
        )
        .await?;

    // ── CLAUDE.md ────────────────────────────────────────────────────────────
    let claude_md_path = path.join("CLAUDE.md");
    let code_graph_content = get_claude_md_content();

    let claude_md_status = if claude_md_path.exists() {
        if force {
            tokio::fs::write(&claude_md_path, code_graph_content).await?;
            "overwritten (--force)"
        } else {
            let existing_content = tokio::fs::read_to_string(&claude_md_path).await?;
            if existing_content.contains(CODE_GRAPH_MARKER) {
                "already up to date"
            } else {
                let merged = format!(
                    "{}\n\n---\n\n{}",
                    code_graph_content,
                    existing_content.trim_start()
                );
                tokio::fs::write(&claude_md_path, merged).await?;
                "updated (instructions prepended)"
            }
        }
    } else {
        tokio::fs::write(&claude_md_path, code_graph_content).await?;
        "created"
    };

    // ── .gngignore ───────────────────────────────────────────────────────────
    let ignore_path = path.join(".gngignore");
    let gngignore_status = if !ignore_path.exists() && !path.join(".glignore").exists() {
        let ignore_content = "\
# Ganglia ignore patterns — paths here are excluded from indexing
# Syntax: one pattern per line, # for comments

# Dependencies
node_modules
vendor
.local

# Build outputs
target
dist
build
.next
.nuxt
.output

# Environment & secrets
.env*
*.key
*.pem
credentials*

# Generated files
*.min.js
*.map
*.d.ts
coverage
__pycache__
";
        tokio::fs::write(&ignore_path, ignore_content).await?;
        "created"
    } else {
        "already exists"
    };

    // ── .gitignore ───────────────────────────────────────────────────────────
    let gitignore_path = path.join(".gitignore");
    let gl_gitignore_marker = "# ganglia / code graph generated data";
    let gitignore_status = if gitignore_path.exists() {
        let existing = tokio::fs::read_to_string(&gitignore_path)
            .await
            .unwrap_or_default();
        if !existing.contains(".gng/") && !existing.contains(".gl/") && !existing.contains(".cg\n")
        {
            let appended = format!(
                "{}\n\n{}\n.gng/\n",
                existing.trim_end(),
                gl_gitignore_marker
            );
            tokio::fs::write(&gitignore_path, appended).await?;
            "updated (added .gng/)"
        } else {
            "already excludes .gng/"
        }
    } else {
        let new_content = format!("{}\n.gng/\n", gl_gitignore_marker);
        tokio::fs::write(&gitignore_path, new_content).await?;
        "created"
    };

    // ── MCP wiring (all detected clients) ────────────────────────────────────
    let _client_reports = register_mcp_server_all();

    let abs_path = path.canonicalize().unwrap_or_else(|_| path.clone());
    let mcp_json_path = abs_path.join(".mcp.json");
    // NOTE: the entry is written with the CWD-relative "." (the `gng mcp` default),
    // never an absolute path. Claude Code launches a project-scoped MCP server with
    // cwd = the workspace root, so "." resolves to whichever checkout is open —
    // which makes .mcp.json committable and correct in every git worktree and on
    // every teammate's machine. An absolute path here pins the file to one clone.
    // (`gng squad` deliberately overrides this with GNG_GRAPH_SCOPE when it wants
    // all agents attached to the parent repo's graph — see conductor::squad.)

    let mcp_json_status = if !mcp_json_path.exists() || force {
        let mcp_json = serde_json::json!({
            "mcpServers": { "ganglia": ganglia_mcp_entry() }





        });
        if let Ok(out) = serde_json::to_string_pretty(&mcp_json) {
            match tokio::fs::write(&mcp_json_path, out).await {
                Ok(_) => "created",
                Err(_) => "write failed",
            }
        } else {
            "write failed"
        }
    } else {
        let existing = tokio::fs::read_to_string(&mcp_json_path)
            .await
            .unwrap_or_default();
        if !existing.contains("\"ganglia\"") {
            if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&existing)
                && let Some(servers) = v.pointer_mut("/mcpServers").and_then(|s| s.as_object_mut())
            {
                servers.insert("ganglia".to_string(), ganglia_mcp_entry());
                if let Ok(out) = serde_json::to_string_pretty(&v) {
                    let _ = tokio::fs::write(&mcp_json_path, out).await;
                }
            }
            "updated (ganglia entry added)"
        } else {
            // Present, but it may still carry the absolute project path older
            // versions wrote. Repair it here so an existing project becomes
            // worktree-portable without needing `--force`.
            match mcp_config::heal_file(&abs_path) {
                mcp_config::Heal::Healed { was } => {
                    eprintln!(
                        "  .mcp.json: rewrote absolute path {was} to `.` (portable across worktrees/clones)"
                    );
                    "repaired (made path-portable)"
                }
                _ => "already configured",
            }
        }
    };

    // Hooks: install by default. Quiet on success, loud on failure (failure means
    // session-start / pre-edit nudges won't fire, which the user should know about).
    hooks::heal_broken_settings(Some(&abs_path));
    let hooks_status = match hooks::install_scoped_with_consent(&abs_path, force) {
        Ok(true) => "installed (this project only)",
        Ok(false) => "skipped — add later with `gng hooks`",
        Err(e) => {
            eprintln!(
                "warning: could not install per-project hooks ({e}). Run `gng hooks` manually."
            );
            "FAILED — run `gng hooks`"
        }
    };

    // Ship gng's skills + slash commands into <project>/.claude/. Project-scoped
    // only; write-if-missing unless --force. Never touches global config.
    let asset_results = scaffold::write_claude_assets(&abs_path, force);
    let mut n_commands = 0usize;
    let mut n_skills = 0usize;
    for st in &asset_results {
        match st {
            scaffold::AssetStatus::Failed(p, err) => {
                eprintln!("warning: could not write .claude/{p}: {err}");
            }
            other if other.rel_path().starts_with("commands/") => n_commands += 1,
            other if other.rel_path().starts_with("skills/") => n_skills += 1,
            _ => {}
        }
    }

    // Best-effort first-paint of the diagrams workspace. Silent — local .mmd
    // files are written under .gng/diagrams/. Upload step is skipped unless
    // the user opted in via the init prompt above.
    let _ = diagrams::run(diagrams::DiagramsArgs {
        path: path.clone(),
        no_upload: !config.diagrams_auto_upload.unwrap_or(false),
        quiet: true,
    })
    .await;

    // ── Summary — what was wired + the one thing the user must do next. ───────
    let logged_in = !license::LicenseCache::load().key.is_empty();
    println!();
    println!("✓ Ganglia initialized · {project_name}");
    println!();
    println!("  Wired into THIS project only (init-gated — nothing global):");
    println!("    .mcp.json    {mcp_json_status}");
    println!("    CLAUDE.md    {claude_md_status}");
    println!("    .claude/     {n_commands} slash commands + {n_skills} skills");
    println!("    hooks        {hooks_status}");
    println!("    .gngignore   {gngignore_status}");
    println!("    .gitignore   {gitignore_status}");
    println!();
    println!("  Next → restart your AI client (or run /mcp → reconnect) so it picks up");
    println!("         .mcp.json and loads the code-graph tools.");
    if !logged_in {
        println!("  Tip  → `gng login` adds cross-session memory + cloud features (optional).");
    }

    Ok(())
}

/// Load `~/.gng/env` (dotenv-style KEY=VALUE) into the process env without
/// overriding values the shell already set. Lets users persist GL_MEMOS_KEY,
/// GL_SMART_READ, GL_MEMOS_SELF_HOSTED, etc. once and have every `gng mcp`
/// pick them up automatically.
fn load_persistent_env() {
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    let path = std::path::Path::new(&home).join(".gng").join("env");
    let Ok(content) = std::fs::read_to_string(&path) else {
        return;
    };
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches(|c| c == '"' || c == '\'');
        if key.is_empty() || std::env::var_os(key).is_some() {
            continue;
        }
        unsafe {
            std::env::set_var(key, val);
        }
    }
}

/// Register Ganglia as an MCP server across every detected AI client.
/// Returns one report per writer so the caller can render a summary.
fn register_mcp_server_all() -> Vec<install::InstallReport> {
    load_persistent_env();
    install::register_all_detected()
}

/// `gng register` — re-wires every detected AI client without touching
/// .gng/ or CLAUDE.md. Use after a fresh shell, after deleting a client's
/// config, or in CI sanity checks. Idempotent.
fn run_register() {
    let reports = register_mcp_server_all();
    println!("AI clients:");
    install::print_summary(&reports);
    println!();
    println!("Restart your AI client(s) to pick up the change.");
}

/// `gng skills sync` — write/refresh gng's shipped skills + slash commands
/// into <path>/.claude/ without doing a full `gng init`.
fn run_skills_sync(path: PathBuf, force: bool) {
    let (mut created, mut refreshed, mut present, mut failed) = (0, 0, 0, 0);
    for st in scaffold::write_claude_assets(&path, force) {
        match st {
            scaffold::AssetStatus::Created(_) => created += 1,
            scaffold::AssetStatus::Refreshed(_) => refreshed += 1,
            scaffold::AssetStatus::AlreadyPresent(_) => present += 1,
            scaffold::AssetStatus::Failed(p, e) => {
                failed += 1;
                eprintln!("  ✗ {p}: {e}");
            }
        }
    }
    println!(
        "skills sync: {created} created, {refreshed} refreshed, {present} already present, {failed} failed"
    );
    if !force && present > 0 {
        println!("  (run `gng skills sync --force` to overwrite existing files)");
    }
}

/// Smoke-test that the MCP binary is fit to spawn. Wired into the
/// SessionStart hook in `.claude/settings.json` so a broken binary or a
/// missing self-hosted memory-server fails LOUDLY at the start of a
/// session — before the LLM has a chance to silently fall back to built-in
/// tools and write to the wrong path.
///
/// Prints one JSON line on stdout and exits 0 on pass, 1 on fail. Keep
/// it cheap — runs on every session start.
fn run_mcp_self_test() {
    use serde_json::json;
    let mut checks: Vec<(&str, bool, String)> = Vec::new();

    // 1. Binary version reads — confirms the executable itself is sane.
    let version = env!("CARGO_PKG_VERSION");
    checks.push(("binary_version", true, version.to_string()));

    // 2. Current directory exists + is readable. The MCP defaults to `.`
    //    so a deleted/unreadable cwd would crash on spawn.
    let cwd_ok = std::env::current_dir()
        .ok()
        .filter(|p| p.is_dir())
        .is_some();
    checks.push(("cwd_readable", cwd_ok, String::new()));

    // 2b. Repair a non-portable `.mcp.json` (absolute project path) in the cwd.
    //     Runs at SessionStart, so a config broken by an older `gng init` — or
    //     inherited by a fresh git worktree — heals before anyone notices.
    //     Reported, never fatal: a stale path is a warning, not a dead session.
    if let Ok(cwd) = std::env::current_dir() {
        let detail = match mcp_config::heal_file(&cwd) {
            mcp_config::Heal::Healed { was } => {
                format!("repaired: {was} -> . (restart to pick up)")
            }
            mcp_config::Heal::SquadManaged => "squad worktree (absolute path is deliberate)".into(),
            mcp_config::Heal::AlreadyPortable => String::new(),
            mcp_config::Heal::NotPresent => "skipped (no .mcp.json)".to_string(),
        };
        checks.push(("mcp_json_portable", true, detail));
    }

    // 3. If GL_MEMOS_SELF_HOSTED is set, verify the prod memory-server is
    //    reachable. Skip the check (and report "skipped") when unset so
    //    fresh installs without a self-hosted backend still pass.
    let memos_url = std::env::var("GL_MEMOS_SELF_HOSTED").unwrap_or_default();
    if memos_url.trim().is_empty() {
        checks.push((
            "memory_server",
            true,
            "skipped (no GL_MEMOS_SELF_HOSTED)".to_string(),
        ));
    } else {
        // Convert `.../product` style URLs to the underlying root for /health.
        let base = memos_url
            .trim_end_matches('/')
            .strip_suffix("/product")
            .unwrap_or_else(|| memos_url.trim_end_matches('/'));
        let health = format!("{}/health", base);
        let ok = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .get(&health)
            .call()
            .map(|r| r.status() == 200)
            .unwrap_or(false);
        checks.push(("memory_server", ok, health));
    }

    let all_ok = checks.iter().all(|(_, ok, _)| *ok);
    let report = json!({
        "ok": all_ok,
        "version": version,
        "checks": checks.iter().map(|(name, ok, detail)| json!({
            "name": name,
            "ok": ok,
            "detail": detail,
        })).collect::<Vec<_>>(),
    });
    println!("{}", report);
    if !all_ok {
        std::process::exit(1);
    }
}

pub(crate) fn get_claude_md_content() -> &'static str {
    r#"# Ganglia — Code Graph MCP

This project has a Ganglia MCP server. Use these tools instead of built-in file/search tools —
they read a pre-built call graph and return structured results at a fraction of the token cost.

---

## Session start (automatic — do not ask the user)

1. `code_overview()` — confirm nodes > 0. If 0, the MCP server is still indexing — wait 10s and call it again. Do NOT run gng watch; the MCP server handles indexing automatically.
2. `code_memory(action="recall", text="project context decisions preferences")` — restore prior context silently.
3. If user mentions `/clear` or context feels empty: `code_checkpoint(action="restore")`
4. First time in this project: `code_summary()` then `code_hotspots(type="called")`

---

## Intent → workflow

**Fix a bug or error**
`code_trace(name)` → `code_test_for(name)` → fix → `code_build()` → `code_test(filter=name)`

**Add a feature**
`code_rules(scope="frontend|backend")` → `code_related(name)` → implement → `code_verify_edit(name)` → `code_build()` → `code_test()`

**Rename a symbol**
`code_impact(name, depth=2)` → `code_rename_symbol(old, new, dry_run=true)` → apply → `code_build()`

**Reshape an API across all callers** (args change, not just name)
Edit the definition first → `code_propagate(symbol)` → rewrite each callsite → `code_verify_edit(file=...)` per file

**Move a function to another file** (TS/JS)
`code_safe_move(name, to="path/file.ts", dry_run=true)` → `code_safe_move(..., dry_run=false)`

**What breaks if I change X**
`code_impact(name, depth=2)`

**Explain or understand a symbol**
`code_context(name, compact=true)` → `code_changelog(name)` → `code_related(name)`

**Review a diff or PR**
`code_diff_context()` → inspect callers of changed functions

**Find dead / unused code**
`code_dead()`

**Audit before a release**
`code_breaking_changes(base="vX.Y.Z")` → `code_cycles()` → `code_duplicates()` → `code_dead()`

**Debug a build failure**
`code_build()` → fix CRITICAL/HIGH dependents first → `code_build()` → `code_test()`

**How does /api/X work end-to-end**
`code_route_trace(route="/api/X", method="GET")`

**What are this project's conventions**
`code_rules(scope="frontend|backend|testing|all")` — call this before any frontend or backend work

**Make a doc available to the team / answer from project docs**
`doc_index(path="…")` — index a markdown/CSV/txt/etc. doc, and sync it to the web
dashboard's Docs tab (best-effort, license-gated) so the team can browse it. To read
indexed docs without loading the whole file:
`doc_toc(doc_id)` → `doc_get(doc_id, section)` → `doc_query(doc_id, keyword)`.
Prefer this over pasting file contents into the prompt.

**Parallel agents — Squad (`gng squad`)**
A squad is a team of AI agents, one per subtask, each in its own git worktree, supervised
together. Use it for genuinely **independent** work that splits cleanly by domain/file; for
ordered/dependent work use a single agent. Lifecycle:
- `gng squad new "<feature>"` — decompose a feature, launch one agent per subtask.
- `gng squad ls` — live roster: per-agent status, branch, dirty/changes.
- `gng squad attach` / `grid` / `tui` — drive agents (one window each / tiled broadcast / dashboard).
- `gng squad post --to <agent> "<msg>"` / `broadcast "<msg>"` — message one or all agents.
- `gng squad master start` — optional supervisor: auto-handles routine prompts, escalates risky
  ones (`inbox`/`answer`/`approve`/`deny`).
- `gng squad conflicts` — file-overlap conflicts across agents (pauses the involved ones).
- `gng squad merge` — merge clean agents into base **after** the semantic-conflict gate.
- `gng squad kill --force` — tear down + remove all squad worktrees (use `--force` if dirty).

**`gng squad tui` — dashboard keys**: sidebar = agent roster, main pane = focused transcript.
- `1-9` jump to agent · `Tab`/`j`/`k` switch agent · `↑↓ PgUp/PgDn Home/End` + wheel scroll.
- `Ctrl+F` find-in-transcript (`n`/`N` step matches, `Esc` clears).
- `d` transcript/diff · `g` activity tree · `Enter`/`i` reply · `b` broadcast · `a` add agent ·
  `r` run · `s` stop · `/` command palette · `q` quit.
- `m` merge the focused agent — confirm/preview modal showing commits, git-clean/conflict state,
  memories to fold, plus the semantic gate (`run_ci`). `y` merges, `n`/`Esc` cancels, `v` re-checks.
  On confirm it merges, folds that agent's memory into this project (provenance-tagged), and
  retires the worktree + branch.
- Theme: a global `~/.gng/theme.toml` — set `base` (`dark`/`light`/`mono`) and override any color
  token. `/theme` applies it live. (`NO_COLOR` / `GNG_THEME` force a base preset.)

**Fold a member's memory into yours (any time, not just on merge):**
`gng recall import --from <agent-ganglion> [--to <proj>] [--query|--category|--id|--limit|--dry-run]`
copies engrams into the current project, provenance-tagged (`imported`, `from:<src>`, `src-id:<orig>`)
and idempotent. Run `gng recall import` with **no** `--from` for an interactive picker. Ganglion
names come from `gng recall list`.

⚠️ **Headless gotcha:** `gng squad new`/`attach`/`grid`/`tui` need a **TTY** — they launch a
zellij/tmux multiplexer and panic with `ENOTTY` in a non-interactive agent session. When YOU
(an AI) run headless, do **not** call `gng squad new`; spawn background subagents (the
platform's Agent/Task tool) for the parallel work instead — same fan-out, trackable. Reserve
real `gng squad` for a human at an interactive terminal.

**Semantic-conflict gate (before merging parallel work)**
Git can merge clean while the build breaks (a contract change on one side breaks callers on the
other). Always gate on:
- `gng conductor --ci <base> <head>` — pre-merge gate; exits non-zero on a real conflict.
- `code_worktree_conflicts` — conflicts between the current worktree and the others.
- `code_claim_symbol(symbol)` — soft-lock a symbol so parallel agents don't clobber it.
Use these any time more than one branch/agent touches the same code.

**Planning where/how to build a feature (Conductor AI)**
- `gng conductor --suggest "<feature>"` — ranks where in *this* codebase the feature
  belongs (semantic when an embedding index exists, else keyword). Run this before
  guessing which files to touch.
- `gng conductor --plan "<feature>"` — an LLM implementation plan grounded in the real
  code (cites actual files/symbols). Prefer this over an ungrounded plan.
- `gng conductor --embed-index` — build the embedding index so `--suggest` ranks by
  meaning. Needs a local ollama on `127.0.0.1:11434` — NOT `localhost`, which under
  Remote-SSH resolves to an ssh-forwarded `::1`. Run it detached: the pass can take
  well over an hour on a large graph, and it reports `Embedding N/TOTAL` as it goes.
  Progress is persisted per chunk, so an interrupted run resumes rather than restarting.

Matching slash commands (`/conductor-check`, `/conductor-suggest`, `/conductor-plan`) are
written into `.claude/commands/` by `gng skills sync`.

---

---

## Tool substitutions — enforced by hooks

Native Read/Grep/Glob/Edit/Write/Bash on code files are **blocked** in this project by Ganglia hooks. Use the graph-native equivalent:

| Instead of | Use |
|---|---|
| Glob, ls, find | `code_files()` or `code_toc(path)` |
| Grep / rg / ag / ack | `code_grep(pattern, max_results=5)` |
| Read (full file) | `code_get(name)` — use `section="signature"` when you only need the interface |
| Edit / Write on code file | `code_apply_batch(edits=[...])` — validates against graph, atomic |
| git diff | `code_diff_context()` |
| git log | `code_changelog(name)` |
| cargo build / npm run build | `code_build()` |
| cargo test / npm test / pytest | `code_test(filter=name)` |
| eslint / clippy / ruff | `code_lint()` |
| shell one-off | `code_exec(cmd="...", timeout=60)` |

Markdown / JSON / YAML / env / CSV reads + edits pass through — no need to use code_* for those.

---

## Pick the cheapest tool first

When a question has multiple valid answers, prefer the one lower on this ladder — it always uses fewer tokens:

1. **`code_quick(question="...")`** — natural-language router. Sends your question to a small classifier that picks the right tool. Lowest cost on the first probe; use it when you're not sure which tool fits.
2. **`gng_run(code="…js…")` (Code Mode)** — chain 3-10 tool calls in a single sandboxed JS execution. ~10× fewer tokens than calling each tool separately when you're doing multi-step work (e.g. find symbol → read signature → fetch callers → score impact).
3. **Smart tools — LLM digests, not raw source** (require `GL_SMART_READ=true`):
   - `code_smart_read(name, question)` — digest of one function (~50 tokens instead of ~1,800)
   - `code_smart_grep(pattern, question)` — synthesized answer across matches (~100 tokens instead of ~2,000)
   - `code_smart_diff(question)` — explain what changed and its impact
   - `code_smart_context(name)` — cached/derived context summary
4. **Compact forms of plain tools:**
   - `code_get(name, section="signature")` — signatures only, 86% fewer tokens
   - `code_context(name, compact=true)` — signatures of callers + callees, 83% fewer tokens
   - `code_grep(pattern, max_results=5)` — cap noise (default 20 is too much)
5. **Semantic / similarity** (when you don't know the exact name):
   - `code_semantic_search(query="...")` — find code by what it does
   - `code_similar(name)` — find symbols structurally similar to one you have
6. **Plain tools** — `code_get`, `code_grep`, `code_callers`, etc. — only when you need exact source for editing or precise listings.

**Heuristic:** if the user is asking for understanding (not editing), default to a smart tool. If the user is asking for an action (rename, refactor), default to the workflow chain above.

---

## Session-large checkpoint

Large session (>8K tokens hint appears): `code_checkpoint(action="save")` → tell user `/clear` → `code_checkpoint(action="restore")`

---

## Memory rules

- Auto-save important findings: `code_memory(action="save", text="...")`
- Save at session end: what was done, what's left, any gotchas
- Do NOT write to `.claude/memory/` folder — use `code_memory` only (auto-scoped to this project)

---

## Full tool reference

| Task | Tool |
|---|---|
| Don't know which tool | `code_quick(question="...")` |
| Chain multiple tools cheaply | `gng_run(code="const x = gng.code.callers(...); ...")` |
| Project overview | `code_summary()` |
| Architecture diagram | `code_map()` |
| Most critical functions | `code_hotspots(type="called")` |
| File listing | `code_files()` / `code_toc(path)` |
| Search code by regex | `code_grep(pattern, max_results=5)` |
| Search code by name | `code_search(query="...")` |
| Search code by meaning | `code_semantic_search(query="...")` |
| Find symbols similar to X | `code_similar(name)` |
| Read a function | `code_get(name)` or `code_get(name, section="signature")` |
| Read only the signature | `code_signature(name)` |
| Understand a function (no edit) | `code_smart_read(name, question="...")` |
| Synthesize an answer across matches | `code_smart_grep(pattern, question="...")` |
| Explain a diff | `code_smart_diff(question="...")` |
| Who calls X | `code_callers(name)` |
| What X calls | `code_callees(name)` |
| Context: callers + callees | `code_context(name, compact=true)` |
| Related symbols + linked notes | `code_related(name)` |
| Full call chain | `code_trace(name)` |
| Impact analysis | `code_impact(name, depth=2)` |
| Diff + caller impact | `code_diff_context()` |
| Function git history | `code_changelog(name)` |
| Detailed function history | `code_history(name)` |
| Rename (preview first) | `code_rename_symbol(old, new, dry_run=true)` |
| API reshape (all callers) | `code_propagate(symbol)` |
| Pre-edit safety check | `code_verify_edit(name, new_body)` |
| Apply many edits atomically | `code_apply_batch(edits=[...])` |
| Move TS/JS function | `code_safe_move(name, to="path", dry_run=true)` |
| Undo last apply | `code_revert(id)` |
| Data flow into variable | `code_slice(name, variable, line)` |
| Dead code | `code_dead()` |
| Call-graph cycles | `code_cycles()` |
| Duplicate functions | `code_duplicates()` |
| API surface diff | `code_breaking_changes(base="vX.Y")` |
| Tests for a function | `code_test_for(name)` |
| Build | `code_build()` |
| Test | `code_test(filter=name)` |
| Lint | `code_lint()` |
| Run any command (sandboxed) | `code_exec(cmd="...", timeout=60)` |
| HTTP route → handler | `code_route(route="/api/...")` |
| Full request chain | `code_route_trace(route, method)` |
| DB schema | `code_schema(table)` |
| Env var | `code_env(name)` |
| Type definition | `code_type(name)` |
| Type usages | `code_type_usages(name)` |
| Module imports | `code_imports(name)` |
| Project conventions | `code_rules(scope)` |
| Project patterns (framework/style) | `code_patterns()` |
| Save note about code | `code_knowledge(action="save", subject, note, links=[...])` |
| Annotate a function | `code_annotate(name, note)` |
| Session checkpoint | `code_checkpoint(action="save\|restore\|status")` |
| Cross-session memory | `code_memory(action="save\|recall\|browse")` |
| Index documentation | `doc_index()` |
| List indexed docs | `doc_list()` |
| Query doc graph | `doc_query(query)` |
| Get a doc page | `doc_get(name)` |
| Doc table of contents | `doc_toc(name)` |

---

## Ganglion — portable, shareable features (`gng gg`, opt-in via `GL_GANGLION`)

A **Ganglion** captures a feature as a portable, branch-backed, removable object — the
symbols that make it up plus a descriptor — with graph-driven impact analysis (removing a
feature tells you what else must go with it). Enable with `GL_GANGLION=1`.

| Task | Command |
|---|---|
| Capture the current feature | `gng gg save` (writes immediately; `--name`/`--intent`/`--notes` optional) |
| List saved features | `gng gg log` |
| Remove a feature + its dependents | `gng gg rollback <name>` |
| Set the shared registry | `gng gg remote add <url>` (a git URL, or a hosted hub URL ending `/hub`) |
| Publish a feature | `gng gg remote push <name>` — to a hosted hub it uploads over the network authenticated with your license key; to a git remote it pushes the refs |
| Fetch / discover published features | `gng gg remote pull <name>` / `search <q>` / `list` (git remotes today; hosted-hub CLI pull/search is rolling out — browse the hub on the web meanwhile) |
| Narrate your reasoning while working | `gng gg chapter "<why / decision / tradeoff>"` — appends a "chapter" to the current session's book |
| Turn on automatic book capture | `gng gg watch install` — installs the session hooks; `gng gg watch uninstall` removes them |
| Read a feature's book | `gng gg show <name>` — renders the captured "why" + chapters |

"GitHub for Ganglia": publish a feature once; a teammate pulls it into their repo with its graph context intact.

### The book — automatic reasoning capture

`gng gg watch install` (opt-in) makes Ganglia record *why* a feature was built, not just
what changed:

- **As you work**, narrate decisions with `gng gg chapter "<why this / what tradeoff>"` —
  one or two sentences per meaningful step, the *why*, not a recap of the diff. Each call
  adds a chapter to the current session's book.
- **At session end**, if new commits landed since the last feature, a `Stop` hook summarizes
  the session and assembles your chapters into a **book** stored on the feature. The book
  travels with the feature through `remote push`/`pull`, so whoever pulls it later — a
  teammate or an AI — gets the reasoning, not just the diff.
- **Read it back** with `gng gg show <name>`, or let a future session recall it for context.

The `gng gg auto-capture` and `gng gg session-pointer` commands are hook targets — the
installed hooks call them; you never run them by hand.

---

## Deliberation (multi-domain or security-sensitive tasks)

Use before implementing tasks that touch multiple domains, require architectural decisions, or involve security:

```
deliberation_start(task="Refactor auth middleware to support OAuth")
deliberation_opinion(session_id, expert="architect", understanding="...", approach="...", concerns=[...], confidence=0.85)
deliberation_opinion(session_id, expert="security", ...)
deliberation_result(session_id)
```

Experts: `architect`, `security`, `database`, `api`, `performance`, `testing`, `devops`, `critic`
"#
}

/// `gng cache-prune` — reclaim disk from caches whose project is gone.
///
/// Only caches carrying an origin marker are eligible; see
/// [`backend::prune_stale_caches`] for why unattributable ones are kept.
fn run_cache_prune(dry_run: bool) -> Result<()> {
    let cache_root = backend::default_cache_root();
    println!("Cache root: {}", cache_root.display());

    if dry_run {
        let mut stale = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&cache_root) {
            for entry in entries.flatten() {
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let Ok(origin) = std::fs::read_to_string(dir.join(backend::ORIGIN_FILE)) else {
                    continue;
                };
                let origin = origin.trim().to_string();
                if !origin.is_empty() && !std::path::Path::new(&origin).exists() {
                    stale.push((dir, origin));
                }
            }
        }
        if stale.is_empty() {
            println!("Nothing to prune.");
            return Ok(());
        }
        println!("Would remove {} cache(s):", stale.len());
        for (dir, origin) in &stale {
            println!(
                "  {}  (project gone: {})",
                dir.file_name().unwrap_or_default().to_string_lossy(),
                origin
            );
        }
        println!("\nRe-run without --dry-run to delete.");
        return Ok(());
    }

    let (removed, freed) = backend::prune_stale_caches(&cache_root)?;
    if removed == 0 {
        println!("Nothing to prune.");
    } else {
        println!(
            "Removed {} cache(s), freed {:.1} GB.",
            removed,
            freed as f64 / 1_073_741_824.0
        );
    }
    Ok(())
}

async fn run_stats(_args: &Args, path: PathBuf) -> Result<()> {
    let project_config = project::ProjectConfig::load_or_create(&path).await?;
    let graph_name = project_config.graph_name.clone();
    let redis_url = format!(
        "redis://{}:{}",
        project_config.redis_host, project_config.redis_port
    );

    println!("gng stats — {}", project_config.name);
    let backend_label = display_backend(&project_config.backend);
    if backend_label != "local" {
        println!("  Backend: {backend_label}");
    }
    {
        let cache = license::LicenseCache::load();
        if cache.key.is_empty() {
            println!("  Auth:    not logged in (gng login)");
        } else {
            let tier_label = match cache.tier {
                license::Tier::Free => "FREE",
                license::Tier::Pro => "PRO",
                license::Tier::Team => "TEAM",
            };
            let who = if cache.email.is_empty() {
                "—".to_string()
            } else {
                cache.email.clone()
            };
            println!("  Auth:    {who} · {tier_label}");
        }
    }
    println!();

    // Embedded path: skip all shared-service health checks, just show graph stats
    if project_config.backend == "cozo" {
        let cozo_path = backend::resolve_cozo_path(&path);
        if !cozo_path.exists() {
            println!();
            println!(
                "⚠ No graph file yet. Open this project in your AI client — the MCP server indexes it automatically on first run."
            );
            return Ok(());
        }

        let file_size = std::fs::metadata(&cozo_path).map(|m| m.len()).unwrap_or(0);
        println!(
            "File size: {} bytes ({:.1} KB)",
            file_size,
            file_size as f64 / 1024.0
        );
        println!();

        let config = config::Config {
            watch_path: path.clone(),
            redis_host: project_config.redis_host.clone(),
            redis_port: project_config.redis_port,
            graph_name: graph_name.clone(),
            flush_interval_ms: 100,
            exclude_patterns: project_config.exclude_paths.clone(),
        };
        let store = backend::open_store("cozo", &path, &config).await?;
        let stats = store.get_stats().await?;
        println!("Graph contents:");
        println!("  Nodes: {}", stats.nodes);
        println!("  Edges: {}", stats.edges);

        // Index state (from change detector)
        let index_state = change_detector::IndexState::load(&path);
        if !index_state.last_index_at.is_empty() {
            println!();
            println!(
                "Last index: {}",
                change_detector::time_since_last_index(&index_state)
                    .unwrap_or_else(|| index_state.last_index_at.clone())
            );
            println!("Tracked files: {}", index_state.file_hashes.len());
        }

        return Ok(());
    }

    // === DEPENDENCY HEALTH CHECKS ===
    println!("Dependencies:");

    // Check Redis connection
    let redis_status = match redis::Client::open(redis_url.clone()) {
        Ok(client) => {
            match ConnectionManager::new(client).await {
                Ok(mut conn) => {
                    // Try a PING
                    let ping: redis::RedisResult<String> =
                        redis::cmd("PING").query_async(&mut conn).await;
                    match ping {
                        Ok(_) => ("✓", "connected", Some(conn)),
                        Err(e) => (
                            "✗",
                            Box::leak(format!("ping failed: {}", e).into_boxed_str()) as &str,
                            None,
                        ),
                    }
                }
                Err(e) => (
                    "✗",
                    Box::leak(format!("connection failed: {}", e).into_boxed_str()) as &str,
                    None,
                ),
            }
        }
        Err(e) => (
            "✗",
            Box::leak(format!("invalid URL: {}", e).into_boxed_str()) as &str,
            None,
        ),
    };

    println!(
        "  {} Graph service ({}:{}) - {}",
        redis_status.0, project_config.redis_host, project_config.redis_port, redis_status.1
    );

    // Check FalkorDB module (only if Redis connected)
    let falkor_status = if let Some(mut conn) = redis_status.2 {
        let modules: redis::RedisResult<Vec<Vec<redis::Value>>> = redis::cmd("MODULE")
            .arg("LIST")
            .query_async(&mut conn)
            .await;

        match modules {
            Ok(module_list) => {
                let has_graph = module_list.iter().any(|m| {
                    m.iter().any(|v| {
                        if let redis::Value::Data(data) = v {
                            let s = String::from_utf8_lossy(data);
                            s.to_lowercase().contains("graph")
                        } else {
                            false
                        }
                    })
                });
                if has_graph {
                    ("✓", "loaded", Some(conn))
                } else {
                    ("✗", "graph module not loaded (wrong service type?)", None)
                }
            }
            Err(_) => ("?", "could not check modules", Some(conn)),
        }
    } else {
        ("✗", "skipped (graph service not connected)", None)
    };

    println!("  {} Graph service - {}", falkor_status.0, falkor_status.1);

    // Check ripgrep (for grep-based tools)
    let rg_status = match std::process::Command::new("rg").arg("--version").output() {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout);
            let ver = version.lines().next().unwrap_or("unknown");
            ("✓", ver.to_string())
        }
        _ => (
            "✗",
            "not found (code_grep, code_test_for won't work)".to_string(),
        ),
    };
    println!("  {} ripgrep - {}", rg_status.0, rg_status.1);

    // Check git (for changelog, diff tools)
    let git_status = match std::process::Command::new("git").arg("--version").output() {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout);
            ("✓", version.trim().to_string())
        }
        _ => (
            "✗",
            "not found (code_changelog, code_diff_context won't work)".to_string(),
        ),
    };
    println!("  {} git - {}", git_status.0, git_status.1);

    println!();

    // === GRAPH STATS (only if FalkorDB connected) ===
    if let Some(mut conn) = falkor_status.2 {
        let nodes: i64 = query_count(&mut conn, &graph_name, "MATCH (n) RETURN count(n)").await;
        let edges: i64 =
            query_count(&mut conn, &graph_name, "MATCH ()-[r]->() RETURN count(r)").await;
        let files: i64 =
            query_count(&mut conn, &graph_name, "MATCH (n:FILE) RETURN count(n)").await;
        let classes: i64 =
            query_count(&mut conn, &graph_name, "MATCH (n:CLASS) RETURN count(n)").await;
        let functions: i64 =
            query_count(&mut conn, &graph_name, "MATCH (n:FUNCTION) RETURN count(n)").await;
        let methods: i64 =
            query_count(&mut conn, &graph_name, "MATCH (n:METHOD) RETURN count(n)").await;

        println!("Graph: {}", graph_name);
        println!("  Total nodes: {}", nodes);
        println!("  Total edges: {}", edges);
        println!();
        println!("  Breakdown:");
        println!("    Files:     {}", files);
        println!("    Classes:   {}", classes);
        println!("    Functions: {}", functions);
        println!("    Methods:   {}", methods);

        if nodes == 0 {
            println!();
            println!(
                "  ⚠ Graph is empty. Open in your AI client — the MCP server indexes on first run."
            );
        }
    } else {
        println!("Graph: (unavailable — graph service not connected)");
        println!();
        println!(
            "  Shared backend: make sure your graph service is reachable on the configured port."
        );
    }

    // === LOCAL FILES ===
    println!();
    println!("Local:");
    // Prefer the new .gng-branded names but fall back to the legacy ones so
    // unmigrated projects still doctor cleanly.
    fn resolve(path: &std::path::Path, modern: &str, legacy: &str) -> (bool, String) {
        let m = path.join(modern);
        if m.exists() {
            return (true, modern.to_string());
        }
        let l = path.join(legacy);
        (
            l.exists(),
            if l.exists() {
                legacy.to_string()
            } else {
                modern.to_string()
            },
        )
    }
    let (cfg_ok, cfg_name) = resolve(&path, ".gng.json", ".code-graph.json");
    let (struct_ok, struct_name) =
        resolve(&path, ".gng/structure.json", ".code-graph/structure.json");
    let (ann_ok, ann_name) = resolve(
        &path,
        ".gng/annotations.json",
        ".code-graph/annotations.json",
    );
    println!("  {} {}", if cfg_ok { "✓" } else { "✗" }, cfg_name);
    println!("  {} {}", if struct_ok { "✓" } else { "✗" }, struct_name);
    println!("  {} {}", if ann_ok { "✓" } else { "✗" }, ann_name);

    Ok(())
}

async fn query_count(conn: &mut ConnectionManager, graph_name: &str, query: &str) -> i64 {
    let result: redis::RedisResult<redis::Value> = redis::cmd("GRAPH.QUERY")
        .arg(graph_name)
        .arg(query)
        .query_async(conn)
        .await;

    match result {
        Ok(redis::Value::Bulk(arr)) => {
            if arr.len() >= 2
                && let redis::Value::Bulk(data) = &arr[1]
                && !data.is_empty()
                && let redis::Value::Bulk(row) = &data[0]
                && !row.is_empty()
                && let redis::Value::Int(count) = &row[0]
            {
                return *count;
            }
            0
        }
        _ => 0,
    }
}

async fn run_serve(args: &Args, path: PathBuf, port: u16) -> Result<()> {
    let project_config = project::ProjectConfig::load_or_create(&path).await?;
    let graph_name = project_config.graph_name.clone();

    info!(
        "Starting visualization server for '{}'",
        project_config.name
    );

    let config = config::Config {
        watch_path: path.clone(),
        redis_host: project_config.redis_host.clone(),
        redis_port: project_config.redis_port,
        graph_name,
        flush_interval_ms: args.flush_interval_ms,
        exclude_patterns: project_config.exclude_paths.clone(),
    };

    let store = backend::open_store(&project_config.backend, &path, &config)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Could not open project graph: {e}\n\n\
                 If `gng watch` is running on this project, stop it first — \
                 the local graph file is held by the watcher process."
            )
        })?;

    server::run_server(config, store, port).await?;

    Ok(())
}

async fn run_mcp(
    args: &Args,
    path: PathBuf,
    compress: String,
    no_watch: bool,
    supervised: bool,
) -> Result<()> {
    // Resolve to absolute path so the user sees what they're really pointing at
    // (matches `gng init` UX). Falls back to the raw path if canonicalize fails
    // (e.g. dir doesn't exist yet — load_or_create will surface a real error).
    let path = path.canonicalize().unwrap_or(path);

    // Record this bridge ("gng mcp") as the live editor session. The daemon's
    // idle watchdog reads it (via read_pid_file / session_alive) and stays warm
    // while we're connected — otherwise it idle-exits mid-session and the next
    // tool call cold-re-indexes, which the editor sees as an MCP "drop". The
    // RAII guard clears it on disconnect, but only if the pid is still ours so a
    // newer parallel bridge isn't clobbered.
    struct SessionPidGuard(std::path::PathBuf);
    impl Drop for SessionPidGuard {
        fn drop(&mut self) {
            if let Ok(s) = std::fs::read_to_string(&self.0)
                && s.trim() == std::process::id().to_string()
            {
                let _ = std::fs::remove_file(&self.0);
            }
        }
    }
    let _session_pid_guard = {
        let gng_dir = path.join(".gng");
        let _ = std::fs::create_dir_all(&gng_dir);
        let pid_path = gng_dir.join("gng.pid");
        let _ = std::fs::write(&pid_path, std::process::id().to_string());
        SessionPidGuard(pid_path)
    };

    // ── Startup-time actionable error messages ──────────────────────────────
    // Claude Code's MCP panel shows the FIRST line of stderr above the
    // "Reconnect / Disable" buttons. So whenever we bail at startup, we want
    // that first line to tell the user exactly what to fix. Three checks, all
    // cheap, all common failure modes:
    //   1. Not activated — license cache empty.
    //   2. Stale daemon socket — `.sock` file exists but the owning PID is dead.
    //   3. Stale per-project lock — `.gng/lock` exists but no live owner.
    // If any of these are wrong we exit early with a one-line stderr message
    // the panel can render verbatim.
    #[cfg(unix)]
    if !supervised && let Err(msg) = check_mcp_startup_blockers(&path) {
        eprintln!("error: {msg}");
        std::process::exit(1);
    }

    // Daemon-first: parallel Claude Code agents on the same project share
    // a single gng process via this Unix-socket proxy. Without it, each
    // agent spawns its own MCP server, all writing to the same JSONL files
    // — and `delete_engrams` / `load_skills` (and any other rewrite path)
    // race on a shared `.tmp` filename, silently losing data. The daemon
    // serializes all writes through one in-process `Arc<dyn GraphStore>`.
    //
    // If no daemon is alive yet, start one and proxy through it. Falls
    // back to a standalone supervisor only if auto-start fails (CI, broken
    // fork, etc.) — surfaced via stderr so the user notices.
    // Supervisor mode: spawn ourselves as the real server child and restart on
    // crash. The child inherits our stdin/stdout directly (Stdio::inherit), so
    // the AI client's pipe stays open across restarts — it never sees a drop.
    // We only skip supervision when: already supervised, daemon mode, or the
    // caller sets GL_NO_SUPERVISE=1.
    let no_supervise = supervised
        || std::env::var("GL_NO_SUPERVISE")
            .map(|v| v == "1")
            .unwrap_or(false);

    if !no_supervise {
        return run_mcp_supervised(path, compress, no_watch).await;
    }

    // Proxy AFTER the supervision decision, not before. This used to return
    // early, which meant the common path — a daemon is up, so we proxy — ran
    // completely unsupervised: if the bridge panicked, the client's server was
    // simply gone and only a manual reconnect brought it back. Deciding
    // supervision first makes the supervised child the one that proxies, so a
    // bridge crash is restarted underneath a pipe the client never sees drop,
    // exactly as it already worked for the non-daemon path.
    #[cfg(unix)]
    {
        let sock = daemon::socket_path(&path);
        // Check the opt-out BEFORE proxying. This used to sit after, so
        // GL_NO_DAEMON=1 only prevented auto-*starting* a daemon — an already
        // running one still swallowed the session. Tests and one-shot scripts
        // that set it to get an isolated in-process server (the promptfoo suite
        // among them) silently ran against the shared daemon instead, which is
        // exactly what the flag exists to avoid.
        let no_daemon = std::env::var("GL_NO_DAEMON")
            .map(|v| v == "1")
            .unwrap_or(false);
        if daemon::is_alive(&sock) && !no_daemon {
            safe_eprintln(&format!("Proxying to daemon ({})", sock.display()));
            return run_mcp_proxy(sock, path.clone(), no_watch).await;
        }
        // Opt out for tests / one-shot scripts where the daemon overhead
        // isn't worth it. Same env var users already know from supervisor.
        if no_daemon {
            safe_eprintln("GL_NO_DAEMON=1 — skipping daemon auto-start");
        } else {
            // Auto-start the daemon detached, then proxy. Race-safe: if a
            // second `gng mcp` also tries to start, only one will bind the
            // socket; the loser polls and sees the socket alive from the
            // winner. Either way both end up proxying to one process.
            if let Err(e) = auto_start_daemon(&path, no_watch, daemon_startup_wait()).await {
                safe_eprintln(&format!(
                    "warn: daemon auto-start failed ({e}); falling back to standalone supervisor. \
                     Parallel agents on this project will NOT have coordinated writes."
                ));
            } else if daemon::is_alive(&sock) {
                safe_eprintln(&format!(
                    "Proxying to auto-started daemon ({})",
                    sock.display()
                ));
                return run_mcp_proxy(sock, path.clone(), no_watch).await;
            }
        }
    }

    run_mcp_inner(args, path, compress, no_watch, false).await
}

/// Spawn the daemon as a detached process (unless one is already starting) and
/// wait for its socket. Returns once `daemon::is_alive` reports true.
///
/// The wait is for as long as some process holds the per-project daemon lock,
/// up to `wait`. A large project takes ~10s from `_serve` to a bound socket
/// (graph load, then up to 8s of startup index), and that is longer than the
/// old fixed 2s: callers gave up on a daemon that was coming up fine and fell
/// back to a standalone server re-indexing the same store, which is where
/// retries hung. Giving up early only makes sense once nobody holds the lock.
#[cfg(unix)]
async fn auto_start_daemon(
    path: &std::path::Path,
    no_watch: bool,
    wait: std::time::Duration,
) -> Result<()> {
    let sock = daemon::socket_path(path);
    if daemon::is_alive(&sock) {
        return Ok(());
    }
    // A daemon takes the per-project flock *before* it binds the socket, so a
    // held lock means one is already up and still starting. Spawning here is
    // what multiplied daemons: each connect attempt during a slow startup added
    // another, and they all wrote the same store. Wait for the socket instead.
    let already_starting = daemon::lock_is_held(path);
    let log_dir = path.join(".gng");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("daemon.log");
    if !already_starting {
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let exe = std::env::current_exe()?;
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["daemon", "_serve", "-p", &path.to_string_lossy()]);
        if no_watch {
            cmd.arg("--no-watch");
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(log_file));
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        cmd.spawn()?;
    }
    let started = std::time::Instant::now();
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if daemon::is_alive(&sock) {
            return Ok(());
        }
        let waited = started.elapsed();
        // Nobody holds the lock a couple of seconds in: whatever was starting
        // has exited (or never took the lock). Waiting longer cannot help.
        if waited >= std::time::Duration::from_secs(2) && !daemon::lock_is_held(path) {
            anyhow::bail!("daemon exited during startup; check {}", log_path.display());
        }
        if waited >= wait {
            anyhow::bail!(
                "daemon did not bind its socket within {}s; check {}",
                wait.as_secs(),
                log_path.display()
            );
        }
    }
}

/// How long a new `gng mcp` session waits for a daemon that is starting. Kept
/// under the AI client's 30s connect timeout. `GL_DAEMON_STARTUP_WAIT_SECS`.
#[cfg(unix)]
fn daemon_startup_wait() -> std::time::Duration {
    env_secs("GL_DAEMON_STARTUP_WAIT_SECS", 25)
}

/// How long a connected bridge waits for the daemon to come back after it went
/// away. The client is already connected and its calls are queued, so this can
/// be generous. `GL_DAEMON_RECONNECT_WAIT_SECS`.
#[cfg(unix)]
fn daemon_reconnect_wait() -> std::time::Duration {
    env_secs("GL_DAEMON_RECONNECT_WAIT_SECS", 90)
}

/// Best-effort stderr write that swallows EPIPE. Use this instead of
/// `eprintln!` anywhere the parent's pipe might be gone (MCP supervisor,
/// daemon entry, etc.) — the standard macros panic on broken pipe and
/// take the supervisor down with them.
fn safe_eprintln(msg: &str) {
    use std::io::Write;
    let mut s = std::io::stderr().lock();
    let _ = writeln!(s, "{}", msg);
    let _ = s.flush();
}

/// Write an MCP `notifications/message` to stdout so the AI client sees the
/// crash/restart inline — not just buried in its process stderr log.
/// Called only between child exits (no concurrent writer on fd 1). Errors
/// silently swallowed so an already-broken pipe doesn't take the supervisor
/// down before it can attempt the next respawn.
fn mcp_supervisor_notify(level: &str, msg: &str) {
    use std::io::Write;
    // Newline-delimited JSON, matching every other frame on this transport.
    // This used to emit LSP-style `Content-Length:` headers, which a
    // newline-delimited reader sees as two junk lines before the payload —
    // corrupting the stream at the worst possible moment, right after a crash.
    // It was rare while the supervisor only ran for non-daemon sessions; now
    // that the proxy is supervised too, this is the common restart path.
    let frame = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {
            "level": level,
            "logger": "ganglia/supervisor",
            "data": msg,
        }
    });
    let Ok(line) = serde_json::to_string(&frame) else {
        return;
    };
    let mut out = std::io::stdout().lock();
    // Errors swallowed: an already-broken pipe must not take the supervisor
    // down before it can attempt the next respawn.
    let _ = out.write_all(line.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// Id the supervisor uses when replaying the handshake into a fresh bridge.
/// Distinct from the proxy's, so each layer swallows only its own replay.
const SUPERVISOR_REPLAY_ID: &str = "gng-supervisor-reinit";

/// Answer an id that was in flight when the bridge died.
///
/// The alternative is silence, and a client that never hears back waits
/// forever on that call — the request is gone either way, but this way the
/// caller learns it and can retry.
fn interrupted_response(id: &serde_json::Value) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32000,
            "message": "gng MCP server restarted; this call was interrupted. Retry it."
        }
    })
    .to_string()
}

/// True when `line` answers the supervisor's own replayed handshake.
fn is_supervisor_replay_response(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v.get("id")?.as_str().map(|s| s == SUPERVISOR_REPLAY_ID))
        .unwrap_or(false)
}

async fn run_mcp_supervised(path: PathBuf, compress: String, no_watch: bool) -> Result<()> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::signal::unix::{SignalKind, signal};

    // If child has been alive for at least this long before crashing, we treat
    // it as a fresh start and reset the crash counter + backoff.
    const STABLE_UPTIME_SECS: u64 = 30;
    // Give up after this many back-to-back crashes with no recovery.
    const MAX_CONSECUTIVE_CRASHES: u32 = 50;

    let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("gng"));
    let mut consecutive_crashes: u32 = 0;

    // Signal listeners — both forward to child then exit cleanly.
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    // The supervisor relays the session rather than handing the client's pipe
    // to the child. It costs a hop, and it is the only way to keep the promise
    // that every id gets exactly one response: with an inherited pipe the
    // supervisor never sees the bytes, so a request the dying child had
    // already read was simply lost and the caller waited on it forever.
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::unbounded_channel::<Option<String>>();
    tokio::spawn(async move {
        let mut reader = BufReader::new(tokio::io::stdin());
        let mut buf = String::new();
        loop {
            buf.clear();
            match reader.read_line(&mut buf).await {
                Ok(0) | Err(_) => {
                    let _ = stdin_tx.send(None);
                    break;
                }
                Ok(_) => {
                    if stdin_tx.send(Some(buf.clone())).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut stdout = tokio::io::stdout();
    let mut pending: Vec<serde_json::Value> = Vec::new();
    let mut handshake = Handshake::default();
    let mut replay_handshake = false;

    loop {
        // Exponential backoff: 1 2 4 8 16 30 30 30 … (capped at 30s)
        let backoff_secs = if consecutive_crashes == 0 {
            0u64
        } else {
            (1u64 << (consecutive_crashes - 1).min(5)).min(30)
        };
        if backoff_secs > 0 {
            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        }

        let mut cmd = tokio::process::Command::new(&exe);
        cmd.arg("mcp").arg("--supervised").arg("-p").arg(&path);
        if no_watch {
            cmd.arg("--no-watch");
        }
        if compress != "none" {
            cmd.args(["--compress", &compress]);
        }

        // Piped, not inherited: see the relay note above. stderr still goes
        // straight through — it is diagnostics, not protocol.
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("Ganglia MCP server failed to spawn: {e}");
                safe_eprintln(&format!("gng: failed to spawn MCP server: {e}"));
                mcp_supervisor_notify("error", &msg);
                consecutive_crashes += 1;
                if consecutive_crashes >= MAX_CONSECUTIVE_CRASHES {
                    let fatal = format!(
                        "Ganglia MCP server failed to spawn {MAX_CONSECUTIVE_CRASHES} times — giving up."
                    );
                    mcp_supervisor_notify("error", &fatal);
                    return Err(anyhow::anyhow!("{fatal}"));
                }
                continue;
            }
        };

        let Some(mut child_stdin) = child.stdin.take() else {
            return Err(anyhow::anyhow!("child stdin unavailable"));
        };
        let Some(child_stdout) = child.stdout.take() else {
            return Err(anyhow::anyhow!("child stdout unavailable"));
        };
        let mut child_lines = BufReader::new(child_stdout).lines();

        // Bring the replacement up to the state the client believes it is in.
        // The client sent `initialize` once, at connect, and will not repeat it.
        if std::mem::take(&mut replay_handshake) {
            for frame in handshake.replay_frames(SUPERVISOR_REPLAY_ID) {
                if child_stdin.write_all(frame.as_bytes()).await.is_err()
                    || child_stdin.write_all(b"\n").await.is_err()
                {
                    break;
                }
            }
            let _ = child_stdin.flush().await;
        }

        let started_at = Instant::now();
        let mut client_done = false;

        loop {
            tokio::select! {
                incoming = stdin_rx.recv() => match incoming {
                    Some(Some(line)) => {
                        handshake.observe(&line);
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
                            && let Some(id) = v.get("id")
                            && !id.is_null()
                        {
                            pending.push(id.clone());
                        }
                        if child_stdin.write_all(line.as_bytes()).await.is_err()
                            || child_stdin.flush().await.is_err()
                        {
                            break; // child died mid-write; the id is pending
                        }
                    }
                    // Real stdin closed: the client is gone, which is the one
                    // reason to stop for good.
                    _ => { client_done = true; break; }
                },
                outgoing = child_lines.next_line() => match outgoing {
                    Ok(Some(line)) => {
                        if is_supervisor_replay_response(&line) {
                            continue;
                        }
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
                            && let Some(id) = v.get("id")
                        {
                            pending.retain(|p| p != id);
                        }
                        let _ = stdout.write_all(line.as_bytes()).await;
                        let _ = stdout.write_all(b"\n").await;
                        let _ = stdout.flush().await;
                    }
                    _ => break, // child closed its stdout: it is on the way out
                },
                _ = sigterm.recv() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Ok(());
                },
                _ = sigint.recv() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Ok(());
                },
            }
        }

        if client_done {
            drop(child_stdin);
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            return Ok(());
        }

        // The child is gone. Whatever it had not answered, answer now — silence
        // would leave the caller waiting on a reply that can never come.
        for id in pending.drain(..) {
            let line = interrupted_response(&id);
            let _ = stdout.write_all(line.as_bytes()).await;
            let _ = stdout.write_all(b"\n").await;
            let _ = stdout.flush().await;
        }

        let status = match child.wait().await {
            Ok(s) => s,
            Err(e) => {
                safe_eprintln(&format!("gng: error waiting for MCP server: {e}"));
                consecutive_crashes += 1;
                replay_handshake = true;
                continue;
            }
        };

        if status.success() {
            break;
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if matches!(status.signal(), Some(libc::SIGTERM) | Some(libc::SIGINT)) {
                break;
            }
        }

        if started_at.elapsed().as_secs() >= STABLE_UPTIME_SECS {
            consecutive_crashes = 0;
        } else {
            consecutive_crashes += 1;
        }

        if consecutive_crashes >= MAX_CONSECUTIVE_CRASHES {
            let msg = format!(
                "Ganglia MCP server crashed {MAX_CONSECUTIVE_CRASHES} times in a row — \
                 giving up. Restart `gng mcp` or run `gng watch` to reindex."
            );
            safe_eprintln(&format!("gng: {msg}"));
            mcp_supervisor_notify("error", &msg);
            return Err(anyhow::anyhow!(
                "MCP server crashed too many times consecutively"
            ));
        }

        let exit_reason = status
            .code()
            .map(|c| format!("code {c}"))
            .unwrap_or_else(|| "signal".to_string());
        let next_backoff = (1u64 << consecutive_crashes.min(5)).min(30);

        let restart_msg = format!(
            "Ganglia MCP server exited ({exit_reason}) — restarting in {next_backoff}s \
             (crash #{consecutive_crashes}). Tools will resume automatically."
        );
        safe_eprintln(&format!(
            "gng: MCP server exited ({exit_reason}), restarting in {next_backoff}s… (crash #{consecutive_crashes})"
        ));
        mcp_supervisor_notify("warning", &restart_msg);
        replay_handshake = true;

        if consecutive_crashes == 10 {
            let warn = "Ganglia MCP server has crashed 10 times consecutively. \
                        Check your project config or run `gng watch` to reindex.";
            safe_eprintln(&format!("gng: {warn}"));
            mcp_supervisor_notify("warning", warn);
        }
    }

    Ok(())
}

/// How long the startup index may block the MCP handshake before we start
/// serving anyway.
///
/// Must stay comfortably under the client's connect timeout — Claude Code gives
/// up at 30s, and a cold index of a large repo runs for minutes. `None` (set
/// `GL_STARTUP_INDEX_TIMEOUT=0`) restores the old block-until-fully-indexed
/// behaviour for callers that would rather wait than see a partial graph.
fn parse_startup_index_deadline(raw: Option<&str>) -> Option<std::time::Duration> {
    let secs = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_STARTUP_INDEX_SECS);
    (secs > 0).then(|| std::time::Duration::from_secs(secs))
}

/// Measured against a 2,606-file repo: ~9s of fixed startup (store open, config,
/// daemon probe) lands before indexing even begins, so the deadline is the only
/// part we control. 8s keeps the whole handshake near ~17s — real headroom under
/// Claude Code's 30s cutoff on a slower machine, not a photo finish.
const DEFAULT_STARTUP_INDEX_SECS: u64 = 8;

fn startup_index_deadline() -> Option<std::time::Duration> {
    parse_startup_index_deadline(std::env::var("GL_STARTUP_INDEX_TIMEOUT").ok().as_deref())
}

/// Run the startup index, reporting the outcome on stderr. Split out of
/// `run_mcp_inner` so it can be spawned onto its own task and outlive the
/// handshake when the graph is cold.
async fn quick_index_reporting(config: &config::Config, store: backend::Store) {
    match watcher::quick_index(config, store).await {
        Ok(0) => {}
        Ok(count) => eprintln!("Indexed/updated {} files", count),
        Err(e) => eprintln!(
            "Warning: Auto-index failed: {}. Check that the project path is correct and retry.",
            e
        ),
    }
}

async fn run_mcp_inner(
    args: &Args,
    path: PathBuf,
    compress: String,
    no_watch: bool,
    daemon_mode: bool,
) -> Result<()> {
    let path = path.canonicalize().unwrap_or(path);

    // Change CWD to the project root so all path-stripping in the parser
    // (and any subprocess invocations like `cargo build`, `rg`) sees a
    // consistent base. Otherwise an MCP server started from one dir but
    // pointed at another writes files into the graph under a different
    // path shape than `gng watch .` did, and you get duplicate file nodes.
    if let Err(e) = std::env::set_current_dir(&path) {
        eprintln!(
            "Warning: could not chdir to project root {}: {}",
            path.display(),
            e
        );
    }

    load_persistent_env();

    let project_config = project::ProjectConfig::load_or_create(&path).await?;
    let graph_name = project_config.graph_name.clone();

    // Auto-create CLAUDE.md if missing — same content `gng init` writes.
    // Without this rules file, Claude Code will fall back to generic AI patterns
    // instead of using the graph tools, defeating the whole point of the server.
    let claude_md_path = path.join("CLAUDE.md");
    if !claude_md_path.exists() {
        let content = get_claude_md_content();
        if let Err(e) = tokio::fs::write(&claude_md_path, content).await {
            eprintln!("Warning: could not write CLAUDE.md: {}", e);
        } else {
            eprintln!("Created CLAUDE.md with code graph instructions (was missing)");
        }
    }

    // Ganglia is fully init-gated: it installs NO global hooks. This call is now
    // a one-time cleanup that strips any global hooks an older gng left in
    // ~/.claude/settings.json (global_hooks() is empty), so upgrading users stop
    // seeing Ganglia hooks fire in ~ and unrelated repos. Scoped (project) hooks
    // are installed just below, only when this project is initialized (.gng/).
    // heal first so a " (deleted)"-broken command is repaired before the sweep.
    hooks::heal_broken_settings(Some(&path));
    if let Err(e) = hooks::ensure_global_hooks() {
        eprintln!("Warning: could not tidy global settings: {}", e);
    }
    let scoped_settings_path = path.join(".claude").join("settings.json");
    if !scoped_settings_path.exists()
        && path.join(".gng").exists()
        && let Err(e) = hooks::install_scoped_with_consent(&path, false)
    {
        eprintln!("Warning: could not install project hooks: {}", e);
    }

    // Set compression mode via environment variable
    if compress != "none" {
        unsafe {
            std::env::set_var("GL_COMPRESS", &compress);
        }
    }

    // Environment variable overrides (FALKORDB_* or REDIS_*)
    let redis_host = std::env::var("FALKORDB_HOST")
        .or_else(|_| std::env::var("REDIS_HOST"))
        .unwrap_or_else(|_| project_config.redis_host.clone());

    let redis_port = std::env::var("FALKORDB_PORT")
        .or_else(|_| std::env::var("REDIS_PORT"))
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(project_config.redis_port);

    // MCP server logs to stderr to keep stdout clean for JSON-RPC
    eprintln!("Starting MCP server for '{}'", project_config.name);
    eprintln!("Backend: {}", display_backend(&project_config.backend));
    if project_config.backend == "falkor" {
        eprintln!("Graph: {}", graph_name);
        eprintln!("Endpoint: {}:{}", redis_host, redis_port);
    } else {
        eprintln!(
            "Local store: {}",
            backend::resolve_cozo_path(&path).display()
        );
    }
    if compress != "none" {
        eprintln!("Compression: {}", compress);
    }
    eprintln!("Project root: {}", path.display());

    let config = config::Config {
        watch_path: path.clone(),
        redis_host,
        redis_port,
        graph_name,
        flush_interval_ms: args.flush_interval_ms,
        exclude_patterns: project_config.exclude_paths.clone(),
    };

    // Shared-graph mode (squad worktree agent): the first time this worktree
    // starts, seed its graph from the base repo's already-built graph (a
    // consistent cozo snapshot). The agent then opens a normal WRITABLE graph and
    // the incremental indexer only reparses its OWN changed files — "index once"
    // for the squad, while each agent still sees its own edits. Best-effort: any
    // failure falls back to a normal full index.
    if let Some(base) = backend::shared_graph_root()
        .map(|b| b.canonicalize().unwrap_or(b))
        .filter(|b| *b != path)
    {
        match backend::seed_worktree_graph_from_base(&base, &path) {
            Ok(true) => eprintln!(
                "Shared graph: seeded this worktree from base at {} (indexing only diffs)",
                base.display()
            ),
            Ok(false) => {}
            Err(e) => eprintln!("Shared graph: seed skipped ({e}); doing a normal index"),
        }
    }
    let store = backend::open_store(&project_config.backend, &path, &config).await?;

    // quick_index handles empty / partial / no-op cases internally.
    let stats = store.get_stats().await?;
    if stats.nodes == 0 {
        eprintln!("Graph is empty - auto-indexing project...");
    } else {
        eprintln!(
            "Graph loaded: {} nodes, {} edges - checking for changes...",
            stats.nodes, stats.edges
        );
    }

    // One StructureCache shared between the background watcher and the MCP
    // server, so the watcher's incremental indexing keeps code_files' fast
    // path fresh (audit issue 01: stale startup cache reported "No files
    // found" on projects indexed after server start).
    let shared_cache = std::sync::Arc::new(cache::StructureCache::new(
        path.clone(),
        config.exclude_patterns.clone(),
    ));

    // One quiesce state shared by the background watcher and the MCP server so
    // the idle monitor can pause re-indexing while an editor is attached-but-idle.
    let quiesce = daemon_health::QuiesceState::new();
    if no_watch {
        eprintln!(
            "--no-watch: skipping startup auto-index (graph: {} nodes, {} edges)",
            stats.nodes, stats.edges
        );
    } else {
        // Reuse the one open cozo handle for the startup index instead of
        // opening the sqlite file again (Falkor: a fresh client connection).
        let fresh = match store.try_clone_cozo() {
            Some(s) => s,
            None => backend::open_store(&project_config.backend, &path, &config).await?,
        };
        // Don't let a cold graph hold the handshake hostage. A first index of a
        // large repo takes minutes, while MCP clients give up far sooner (Claude
        // Code: 30s) — so a freshly cloned or repointed project reported "failed
        // to connect" and never got the chance to finish. Race the startup index
        // against a deadline: a warm graph wins it and we serve fully indexed as
        // before; a cold one keeps indexing in the background (dropping the
        // JoinHandle does not cancel the task) while the server answers now.
        let index_config = config.clone();
        let indexing =
            tokio::spawn(async move { quick_index_reporting(&index_config, fresh).await });
        match startup_index_deadline() {
            Some(deadline) => {
                if tokio::time::timeout(deadline, indexing).await.is_err() {
                    eprintln!(
                        "Startup index exceeded {}s — serving now; the graph keeps filling in the \
                         background (set GL_STARTUP_INDEX_TIMEOUT=0 to wait for it instead).",
                        deadline.as_secs()
                    );
                }
            }
            None => {
                let _ = indexing.await;
            }
        }

        // Spawn a background file watcher so changes made during this MCP session
        // are picked up without requiring a restart. quick_index already ran so
        // the watcher's initial scan is a no-op; it then idles waiting for events.
        // Share the same open handle with the background watcher too — one
        // physical cozo open per daemon, no self-inflicted open race.
        let watcher_store = match store.try_clone_cozo() {
            Some(s) => s,
            None => backend::open_store(&project_config.backend, &path, &config).await?,
        };
        let watcher_config = config.clone();
        let watcher_cache = shared_cache.clone();
        let watcher_quiesce = quiesce.clone();
        tokio::spawn(async move {
            if let Err(e) = watcher::run_with_cache(
                watcher_config,
                watcher_store,
                parser::CodeParser::new(),
                graph::GraphBuilder::new(),
                Some(watcher_cache),
                Some(watcher_quiesce),
            )
            .await
            {
                eprintln!("Background watcher stopped: {}", e);
            }
        });
        eprintln!("Background file watcher active — graph updates live");
    }

    let mcp_server = std::sync::Arc::new(
        mcp::McpServer::new(store, path.clone())
            .with_structure_cache(shared_cache)
            .with_quiesce(quiesce)
            .with_watch_config(std::sync::Arc::new(config.clone())),
    );

    // Initialize structure cache for fast file lookups
    if let Err(e) = mcp_server.init_cache().await {
        eprintln!("Warning: Failed to initialize cache: {}", e);
    } else {
        eprintln!("Structure cache ready");
    }

    #[cfg(unix)]
    if daemon_mode {
        let sock = daemon::socket_path(&path);
        // Liveness heartbeat — outside observers (statusLine, hooks) read
        // this file to know the daemon is alive without round-tripping the
        // socket. Dropped on process exit by the tokio runtime teardown.
        let signals = daemon_health::HealthSignals {
            last_serve_tick_at: mcp_server.serve_tick(),
            in_flight: mcp_server.in_flight_counter(),
            ..daemon_health::HealthSignals::new()
        };
        let _heartbeat = daemon_health::spawn(path.clone(), signals);
        mcp_server.run_daemon(sock).await?;
    } else {
        mcp_server.run().await?;
    }
    #[cfg(not(unix))]
    mcp_server.run().await?;

    Ok(())
}

async fn run_mcp_server(
    args: &Args,
    path: PathBuf,
    compress: String,
    no_watch: bool,
    daemon_mode: bool,
) -> Result<()> {
    run_mcp_inner(args, path, compress, no_watch, daemon_mode).await
}

/// Relay stdin→socket and socket→stdout for a running daemon.
#[cfg(unix)]
/// Startup blockers detected BEFORE the proxy/daemon is touched. Returning
/// `Err(msg)` causes `run_mcp` to print `error: <msg>` and exit 1, which the
/// AI client's MCP panel renders on the failed row above the Reconnect button.
#[cfg(unix)]
fn check_mcp_startup_blockers(path: &std::path::Path) -> std::result::Result<(), String> {
    // 1. Not activated — most common cause of a hard failure on a fresh box.
    //    LicenseCache::load() returns a default empty cache when the file
    //    isn't present, so a blank `key` means "user never ran `gng login`".
    let lic = crate::license::LicenseCache::load();
    if lic.key.is_empty() {
        return Err(
            "not activated — run `gng login` (or `gng login --key <your-key>` on a headless box) before starting the MCP server"
                .into(),
        );
    }

    // 2. Stale daemon socket — the file exists but the owning PID is dead.
    //    Happens when a previous daemon was SIGKILLed or panicked without
    //    cleaning up the .sock + .pid files. The owning process is gone, so the
    //    socket can never accept a connection — auto-remove it and proceed
    //    instead of forcing the user to `rm` by hand (the old behavior left the
    //    project wedged after every unclean daemon exit).
    //    Only when nobody holds the daemon lock, though. A refused connect is
    //    not proof of death — a busy daemon with a full accept backlog refuses
    //    too — and unlinking a live daemon's socket orphans it: it keeps the
    //    lock, so nothing can replace it, and every new session falls back to a
    //    standalone server re-indexing against the same store.
    let sock = daemon::socket_path(path);
    if sock.exists() && !daemon::is_alive(&sock) && !daemon::lock_is_held(path) {
        match std::fs::remove_file(&sock) {
            Ok(()) => eprintln!("warn: removed stale daemon socket {}", sock.display()),
            Err(e) => {
                return Err(format!(
                    "stale daemon socket at {} could not be removed ({e}). Remove it and try again: rm {}",
                    sock.display(),
                    sock.display(),
                ));
            }
        }
    }

    // 3. Stale per-project lock. Only genuinely stale, though: `Ok(None)` from
    //    try_acquire_lock means the flock is HELD, i.e. a daemon is alive and
    //    still starting up (it takes the lock before it binds the socket). The
    //    old code read that as "stale" and deleted the file — and because
    //    unlinking a flocked path does not release the flock, the next `_serve`
    //    created a NEW inode at the same path and locked it independently. Two
    //    daemons then each believed they owned the project; every connect
    //    attempt during a slow startup added another. Seven of them accumulated
    //    on a 2,606-file repo, all writing the same store ("database is locked"
    //    in the log, file progress running backwards) so it never converged.
    //
    //    A held lock is therefore a reason to leave everything alone. Only a
    //    real filesystem error justifies removing the file; when the lock is
    //    actually free the file is harmless, since a fresh `_serve` re-locks it.
    //    matching socket. `try_acquire_lock` returns Some(guard) when the flock
    //    is genuinely free (drop it so a later `_serve` can take it). Otherwise
    //    the lock file is stale (a dead/zombie holder or a crashed supervisor) —
    //    auto-remove it and proceed; a fresh `_serve` re-creates and re-locks.
    let lock = daemon::lock_path(path);
    if lock.exists() && !daemon::is_alive(&sock) {
        match daemon::try_acquire_lock(&lock) {
            // Free: nothing owns it. Dropping the guard releases it again and
            // the leftover file is inert — a fresh `_serve` will re-lock it.
            Ok(Some(_guard)) => {}
            // Held: a daemon is up and mid-startup. Deleting this is what
            // cloned daemons. Leave it; the caller waits for the socket.
            Ok(None) => {}
            Err(_) => match std::fs::remove_file(&lock) {
                Ok(()) => eprintln!("warn: removed stale lock {}", lock.display()),
                Err(e) => {
                    return Err(format!(
                        "stale lock at {} could not be removed ({e}). Remove it: rm {}",
                        lock.display(),
                        lock.display(),
                    ));
                }
            },
        }
    }

    Ok(())
}

/// Lower this process's OS scheduling priority so the background daemon's
/// indexing/embedding yields to foreground work under CPU contention. Niceness
/// configurable via GL_DAEMON_NICE (default 10; 0 disables). When the box is
/// idle it still gets full CPU — nice only matters when something else wants it.
fn nice_self() {
    let n: i32 = std::env::var("GL_DAEMON_NICE")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(10);
    if n == 0 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        // PRIO_PROCESS, pid 0 = self. Best-effort; ignore failure.
        libc::setpriority(libc::PRIO_PROCESS, 0, n);
    }
}

/// Emit an MCP `notifications/message` so the AI client surfaces a clear
/// "user must re-authorize" message when the daemon dies mid-session — e.g.
/// idle-timeout shutdown, OOM kill, or a panic the supervisor can't restart.
/// Without this, the proxy just disappears and the client shows a generic
/// "MCP exited" error with no actionable guidance.
async fn emit_session_ended_notification(stdout: &mut tokio::io::Stdout) {
    use tokio::io::AsyncWriteExt;
    let msg = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {
            "level": "error",
            "logger": "ganglia",
            "data": "Ganglia session ended unexpectedly. The user may need to re-authorize: run `gng login` and then reconnect this MCP server. (If you saw this after an idle period, the daemon auto-shut-down — clicking Reconnect should restore it.)"
        }
    });
    if let Ok(line) = serde_json::to_string(&msg) {
        let _ = stdout.write_all(line.as_bytes()).await;
        let _ = stdout.write_all(b"\n").await;
        let _ = stdout.flush().await;
    }
}

/// Id used for the `initialize` the proxy replays into a freshly spawned
/// daemon. It must not collide with the client's own id: the client resolved
/// that one during its real handshake, and answering it twice is a protocol
/// violation.
const REPLAY_ID: &str = "gng-proxy-reinit";

/// The client's handshake, remembered so a daemon that starts mid-session can
/// be brought up to the state the client already believes it is in.
///
/// `initialize` is sent exactly once, at connect. When the daemon dies and is
/// respawned the client does not repeat it — so without this the replacement
/// serves a session that was never initialised, losing the negotiated protocol
/// version, the client info, and any per-session server state.
#[derive(Default)]
struct Handshake {
    initialize: Option<String>,
    initialized: Option<String>,
}

impl Handshake {
    /// Remember `line` if it is part of the handshake; ignore everything else.
    fn observe(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        match v.get("method").and_then(|m| m.as_str()) {
            Some("initialize") => self.initialize = Some(line.to_string()),
            Some("notifications/initialized") | Some("initialized") => {
                self.initialized = Some(line.to_string())
            }
            _ => {}
        }
    }

    /// Frames to push into a fresh daemon, in order. Empty until the client has
    /// actually initialised — replaying the notification on its own would put
    /// the daemon in a state nobody asked for.
    fn replay_frames(&self, sentinel: &str) -> Vec<String> {
        let mut out = Vec::new();
        let Some(init) = &self.initialize else {
            return out;
        };
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(init) else {
            return out;
        };
        v["id"] = serde_json::Value::String(sentinel.to_string());
        let Ok(rewritten) = serde_json::to_string(&v) else {
            return out;
        };
        out.push(rewritten);
        if let Some(done) = &self.initialized {
            out.push(done.clone());
        }
        out
    }
}

/// True when `line` answers the proxy's own liveness probe.
fn is_probe_response(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v.get("id")?.as_str().map(|s| s == PROBE_ID))
        .unwrap_or(false)
}

/// True when `line` answers a replayed handshake, and so must be swallowed
/// rather than forwarded to the client.
fn is_replay_response(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v.get("id")?.as_str().map(|s| s == REPLAY_ID))
        .unwrap_or(false)
}

/// How many back-to-back daemon failures the proxy tolerates before it stops
/// trying to hold the connection open itself.
const MAX_RESTARTS: usize = 20;

/// A connection that lasted this long counts as recovery, not as a strike.
/// Mirrors the supervisor's own stable-uptime rule.
const STABLE_CONNECTION: std::time::Duration = std::time::Duration::from_secs(30);

/// Charge a dead connection against the restart budget, or forgive it.
///
/// A daemon that served for a while and then died is ordinary churn — an
/// upgrade, an OOM kill, a crash — and a long session will see several. Only
/// failures arriving back-to-back mean something is actually broken. Counting
/// them for the lifetime of the session instead meant a perfectly healthy
/// day-long session eventually spent its budget and was given up on.
fn restart_budget(spent: usize, connection_lasted: std::time::Duration) -> usize {
    if connection_lasted >= STABLE_CONNECTION {
        0
    } else {
        spent + 1
    }
}

/// Id for the liveness probe the proxy sends when a daemon goes quiet. Its
/// response is swallowed rather than forwarded — the client never asked for it.
const PROBE_ID: &str = "gng-proxy-probe";

/// How long a daemon may say nothing, while calls are outstanding, before we
/// ask it whether it is still there.
fn stall_before_probe() -> std::time::Duration {
    env_secs("GL_PROXY_STALL_SECS", 30)
}

/// How long the probe may go unanswered before the bridge looks for other
/// evidence (the daemon's health file). An overdue probe on its own decides
/// nothing; see [`daemon::judge_liveness`].
fn probe_grace() -> std::time::Duration {
    env_secs("GL_PROXY_PROBE_GRACE_SECS", 10)
}

/// How long a daemon may go without answering anything, with calls
/// outstanding and no sign of life in its health file, before the bridge
/// replaces it. Long on purpose: replacing the shared daemon interrupts every
/// session's in-flight calls, and a loaded box (swap, a big build) can freeze a
/// healthy process for many seconds. `GL_PROXY_WEDGE_SECS`.
fn wedge_ceiling() -> std::time::Duration {
    env_secs("GL_PROXY_WEDGE_SECS", 300)
}

fn env_secs(var: &str, default: u64) -> std::time::Duration {
    std::time::Duration::from_secs(
        std::env::var(var)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default),
    )
}

#[derive(Debug, PartialEq, Eq)]
enum StallAction {
    /// Nothing is wrong, or we are already waiting on a probe.
    Wait,
    /// Ask the daemon whether it is still answering.
    Probe,
    /// The probe is overdue. Look at the daemon's vitals before doing anything.
    ProbeOverdue,
}

/// Decide what to do about a daemon that has gone quiet.
///
/// Silence on its own means nothing: a build can run for minutes without a
/// frame, and probing an idle session would restart healthy daemons for sport.
/// Only silence *with work outstanding* is suspicious, and even an unanswered
/// probe only prompts a look at the health file — it never kills by itself.
fn stall_action(
    calls_outstanding: bool,
    quiet_for: std::time::Duration,
    probe_pending_for: Option<std::time::Duration>,
) -> StallAction {
    if !calls_outstanding {
        return StallAction::Wait;
    }
    match probe_pending_for {
        Some(waited) if waited > probe_grace() => StallAction::ProbeOverdue,
        Some(_) => StallAction::Wait,
        None if quiet_for > stall_before_probe() => StallAction::Probe,
        None => StallAction::Wait,
    }
}

/// The daemon is shared by every session on the project, so one session's
/// stuck connection must not take it down for all of them. A ping on a brand
/// new connection tells "my connection is stuck" apart from "the daemon is
/// gone"; only the second earns a SIGKILL.
async fn daemon_answers_fresh_ping(sock_path: &std::path::Path) -> bool {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let attempt = async {
        let mut stream = tokio::net::UnixStream::connect(sock_path).await.ok()?;
        let probe = format!(r#"{{"jsonrpc":"2.0","id":"{PROBE_ID}","method":"ping"}}"#);
        stream.write_all(probe.as_bytes()).await.ok()?;
        stream.write_all(b"\n").await.ok()?;
        let mut lines = BufReader::new(stream).lines();
        while let Some(line) = lines.next_line().await.ok()? {
            if is_probe_response(&line) {
                return Some(());
            }
        }
        None
    };
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), attempt).await,
        Ok(Some(()))
    )
}

/// Take out a daemon that has stopped answering, if this bridge is the one to
/// do it. Returns whether a kill was sent.
///
/// Two guards against the restart storms several sessions used to cause:
///   * the per-project restart lock — when every bridge decides at once, only
///     the holder acts and the rest just wait for the socket;
///   * the pid we judged is the pid we kill. The pid file is re-read under the
///     lock and must still name the process on the other end of *our* socket;
///     otherwise a replacement is already up and killing it (as the second
///     bridge to time out used to) would start the whole cycle again.
///
/// The socket file is left alone: a dead daemon's socket refuses connections,
/// so `auto_start_daemon` starts a replacement, which unlinks it before binding.
/// Unlinking it here could just as well remove a replacement's fresh socket.
#[cfg(unix)]
fn replace_wedged_daemon(project: &std::path::Path, peer_pid: Option<u32>) -> bool {
    let Some(pid) = peer_pid else {
        return false;
    };
    let Ok(Some(_restart_guard)) = daemon::try_acquire_lock(&daemon::restart_lock_path(project))
    else {
        return false; // another bridge is handling it
    };
    if daemon::read_pid_file(&daemon::socket_path(project)) != Some(pid) {
        return false; // already replaced
    }
    // SIGKILL is not blockable and still lands on a stopped process.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) == 0 }
}

/// Connect to the project's daemon, starting one if nobody owns the project,
/// and waiting up to `wait` for one that is starting. `None` if it never came.
#[cfg(unix)]
async fn connect_daemon(
    project: &std::path::Path,
    sock_path: &std::path::Path,
    no_watch: bool,
    wait: std::time::Duration,
) -> Option<tokio::net::UnixStream> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Ok(st) = tokio::net::UnixStream::connect(sock_path).await {
            return Some(st);
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        // Nobody holds the daemon lock, so whatever socket file is there is a
        // corpse; start a replacement (it unlinks the old file before binding).
        // With the lock held a daemon is running or starting: never touch its
        // socket, just wait for it.
        if !daemon::lock_is_held(project) {
            let _ = auto_start_daemon(project, no_watch, left).await;
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
}

/// Pid of the process on the other end of a daemon socket.
#[cfg(unix)]
fn peer_pid(stream: &tokio::net::UnixStream, sock_path: &std::path::Path) -> Option<u32> {
    stream
        .peer_cred()
        .ok()
        .and_then(|c| c.pid())
        .and_then(|p| u32::try_from(p).ok())
        .or_else(|| daemon::read_pid_file(sock_path))
}

fn epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

async fn run_mcp_proxy(
    sock_path: std::path::PathBuf,
    project: std::path::PathBuf,
    no_watch: bool,
) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    // A dead daemon used to end the session: the copy loop stopped, we emitted a
    // "session ended" notice, and the client lost all of its tools until someone
    // reconnected by hand. The daemon is shared and restartable, so its death is
    // a recoverable event, not the end of the conversation. We restart it and
    // carry on.
    //
    // Forwarding is line-oriented rather than a raw byte copy because surviving
    // a reconnect means knowing where one JSON-RPC frame ends and the next
    // begins — a byte pump cannot resume mid-frame.
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::unbounded_channel::<Option<String>>();
    tokio::spawn(async move {
        let mut reader = BufReader::new(tokio::io::stdin());
        let mut buf = String::new();
        loop {
            buf.clear();
            match reader.read_line(&mut buf).await {
                Ok(0) | Err(_) => {
                    let _ = stdin_tx.send(None); // client closed: clean shutdown
                    break;
                }
                Ok(_) => {
                    if stdin_tx.send(Some(buf.clone())).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut stdout = tokio::io::stdout();
    // Requests forwarded but not yet answered. If the daemon dies holding them,
    // each needs a synthetic error — otherwise the client waits forever on a
    // reply that no longer has anyone to send it.
    let mut pending: Vec<serde_json::Value> = Vec::new();
    let mut restarts = 0usize;
    let mut handshake = Handshake::default();
    let mut replay_handshake = false;
    // Generous, because each iteration is one death event and recovery races the
    // auto-start path: a freshly spawned daemon can exit once or twice before it
    // settles, and a kill-test burned 4 of 5 attempts surviving a single kill.
    // A cap this low turns a recoverable blip into an ended session, which is
    // the failure being fixed. Backoff below keeps a genuinely broken daemon
    // from spinning.

    let mut stream = UnixStream::connect(&sock_path)
        .await
        .with_context(|| format!("cannot connect to daemon at {}", sock_path.display()))?;

    loop {
        let daemon_pid = peer_pid(&stream, &sock_path);
        let (sock_read, mut sock_write) = stream.into_split();
        let mut sock_lines = BufReader::new(sock_read).lines();
        let mut client_done = false;
        let connected_at = std::time::Instant::now();
        // Both clocks are per-connection: a fresh socket has said nothing yet,
        // and any probe outstanding against the old one is moot.
        let mut last_daemon_frame = std::time::Instant::now();
        let mut probe_sent_at: Option<std::time::Instant> = None;
        // When the daemon last went silent on a probe — kept across re-probes,
        // cleared by any frame. Measured against the wedge ceiling.
        let mut unanswered_since: Option<std::time::Instant> = None;
        let mut busy_reported = false;

        // Consume the flag: every path back to the top of this loop arms it
        // again, so reading and clearing it in one step is the honest shape.
        if std::mem::take(&mut replay_handshake) {
            for frame in handshake.replay_frames(REPLAY_ID) {
                if sock_write.write_all(frame.as_bytes()).await.is_err()
                    || sock_write.write_all(b"\n").await.is_err()
                {
                    break;
                }
            }
        }

        loop {
            tokio::select! {
                incoming = stdin_rx.recv() => match incoming {
                    Some(Some(line)) => {
                        handshake.observe(&line);
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
                            && let Some(id) = v.get("id")
                            && !id.is_null()
                        {
                            pending.push(id.clone());
                        }
                        if sock_write.write_all(line.as_bytes()).await.is_err() {
                            break; // daemon gone mid-write
                        }
                    }
                    _ => { client_done = true; break; }
                },
                outgoing = sock_lines.next_line() => match outgoing {
                    Ok(Some(line)) => {
                        // The client resolved its own initialize long ago;
                        // forwarding the replay's answer would be a second
                        // response for an id it has already retired.
                        // Any frame at all is proof the daemon is answering.
                        last_daemon_frame = std::time::Instant::now();
                        unanswered_since = None;
                        busy_reported = false;
                        if is_probe_response(&line) {
                            probe_sent_at = None;
                        } else if !is_replay_response(&line) {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
                                && let Some(id) = v.get("id")
                            {
                                pending.retain(|p| p != id);
                            }
                            let _ = stdout.write_all(line.as_bytes()).await;
                            let _ = stdout.write_all(b"\n").await;
                            let _ = stdout.flush().await;
                        }
                    }
                    _ => break, // daemon closed the connection
                },
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {
                    match stall_action(
                        !pending.is_empty(),
                        last_daemon_frame.elapsed(),
                        probe_sent_at.map(|t| t.elapsed()),
                    ) {
                        StallAction::Wait => {}
                        StallAction::Probe => {
                            let probe = format!(
                                r#"{{"jsonrpc":"2.0","id":"{PROBE_ID}","method":"ping"}}"#
                            );
                            if sock_write.write_all(probe.as_bytes()).await.is_err()
                                || sock_write.write_all(b"\n").await.is_err()
                            {
                                break;
                            }
                            probe_sent_at = Some(std::time::Instant::now());
                            unanswered_since.get_or_insert_with(std::time::Instant::now);
                        }
                        StallAction::ProbeOverdue => {
                            let unanswered = unanswered_since
                                .map(|t| t.elapsed())
                                .unwrap_or_default();
                            let vitals = daemon::read_vitals(&project);
                            let verdict = daemon::judge_liveness(
                                daemon_pid.map_or(daemon::ProcState::Running, daemon::proc_state),
                                vitals.as_ref(),
                                daemon_pid,
                                epoch_secs(),
                                unanswered,
                                wedge_ceiling(),
                            );
                            match verdict {
                                daemon::Liveness::Gone => {
                                    safe_eprintln("daemon process is gone — reconnecting");
                                    break;
                                }
                                daemon::Liveness::Busy => {
                                    if !busy_reported {
                                        busy_reported = true;
                                        safe_eprintln(&format!(
                                            "daemon is slow to answer but alive (heartbeat and serve loop ticking, {} call(s) in flight) — leaving it running",
                                            vitals.and_then(|v| v.in_flight).unwrap_or(0)
                                        ));
                                    }
                                    if unanswered >= wedge_ceiling() {
                                        // The daemon is fine; this connection is
                                        // not. Drop only our own connection.
                                        safe_eprintln(
                                            "no answer on this connection for too long — reconnecting (daemon left running)",
                                        );
                                        break;
                                    }
                                    // Ask again later rather than treating the
                                    // late answer as death.
                                    probe_sent_at = None;
                                    last_daemon_frame = std::time::Instant::now();
                                }
                                daemon::Liveness::Unsure => {}
                                daemon::Liveness::Wedged => {
                                    // One session's stuck connection must not take
                                    // the shared daemon down for all of them: a
                                    // daemon that answers a brand-new connection
                                    // is fine, and only this session reconnects.
                                    if daemon_answers_fresh_ping(&sock_path).await {
                                        safe_eprintln(
                                            "daemon still answers new connections — reconnecting this session only",
                                        );
                                    } else if replace_wedged_daemon(&project, daemon_pid) {
                                        safe_eprintln(&format!(
                                            "daemon silent for {}s with no sign of life — replaced it",
                                            unanswered.as_secs()
                                        ));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if client_done {
            return Ok(());
        }

        // Daemon died. Fail the in-flight requests so nothing hangs, then bring
        // it back. Bounded: a daemon that cannot stay up is a real failure and
        // should surface rather than spin.
        for id in pending.drain(..) {
            let err = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32000,
                    "message": "gng daemon restarted; this call was interrupted. Retry it."
                }
            });
            if let Ok(s) = serde_json::to_string(&err) {
                let _ = stdout.write_all(s.as_bytes()).await;
                let _ = stdout.write_all(b"\n").await;
                let _ = stdout.flush().await;
            }
        }

        restarts = restart_budget(restarts, connected_at.elapsed());
        if restarts > MAX_RESTARTS {
            // Do NOT return Ok here. The client is still attached, so this is
            // not a clean exit: exiting zero tells the supervisor we finished
            // on purpose and it breaks its loop, closing the client's pipe for
            // good. Failing instead gets the whole bridge restarted, which is
            // recoverable, and the client never notices more than a pause.
            safe_eprintln("daemon died repeatedly; asking to be restarted");
            emit_session_ended_notification(&mut stdout).await;
            anyhow::bail!("daemon failed {MAX_RESTARTS} times back-to-back");
        }
        safe_eprintln(&format!(
            "daemon connection lost — restarting it (attempt {restarts}/{MAX_RESTARTS})"
        ));
        // Ramp up so a daemon that cannot stay up backs off instead of thrashing,
        // while a one-off death still recovers promptly. Capped so a long-lived
        // session never waits minutes to come back.
        let backoff = std::cmp::min(200 * restarts as u64, 2_000);
        tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
        // Wait for the replacement rather than racing it: a large project's
        // daemon needs ~10s to bind, and giving up sooner ended the session
        // (and its retries) on a daemon that was about to come up.
        match connect_daemon(&project, &sock_path, no_watch, daemon_reconnect_wait()).await {
            Some(st) => {
                safe_eprintln("daemon back; session continues");
                stream = st;
                replay_handshake = true;
            }
            None => {
                // Same reasoning as the budget check above: the client is still
                // there, so failing is what gets us replaced. Returning Ok
                // would read as a deliberate exit and end the session.
                safe_eprintln("could not reconnect to the daemon; asking to be restarted");
                emit_session_ended_notification(&mut stdout).await;
                anyhow::bail!("daemon did not come back after a restart");
            }
        }
    }
}

#[cfg(unix)]
/// Handle `gng daemon <action>`.
async fn run_daemon_cmd(args: &Args, action: &str, path: PathBuf, no_watch: bool) -> Result<()> {
    let sock = daemon::socket_path(&path);
    match action {
        "start" | "_serve" => {
            if action == "start" {
                // Spawn a detached child that re-invokes `gng daemon _serve -p <path>`
                if daemon::is_alive(&sock) {
                    eprintln!("Daemon already running ({})", sock.display());
                    return Ok(());
                }
                let log_dir = path.join(".gng");
                let _ = std::fs::create_dir_all(&log_dir);
                let log_path = log_dir.join("daemon.log");
                let log_file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path)?;
                let exe = std::env::current_exe()?;
                let mut cmd = std::process::Command::new(exe);
                cmd.args(["daemon", "_serve", "-p", &path.to_string_lossy()]);
                if no_watch {
                    cmd.arg("--no-watch");
                }
                cmd.stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::from(log_file));
                // Detach from the current process group so the daemon survives
                // when the terminal exits.
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    cmd.process_group(0);
                }
                cmd.spawn()?;
                // Wait briefly for the daemon to bind the socket, then confirm.
                for _ in 0..20 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    if daemon::is_alive(&sock) {
                        eprintln!("Daemon started ({})", sock.display());
                        eprintln!("Log: {}", log_path.display());
                        return Ok(());
                    }
                }
                eprintln!(
                    "Daemon may still be starting — check {}",
                    log_path.display()
                );
                return Ok(());
            }
            // action == "_serve": this is the long-lived daemon process,
            // spawned detached by the `start` branch above or by
            // auto_start_daemon. Take the exclusive per-project lock and hold
            // it for our whole lifetime. If a startup race spawned more than
            // one `_serve`, only the lock winner runs the server; every loser
            // reaches Ok(None) here and exits — so a duplicate daemon can
            // never come up, no matter how the spawns interleave.
            let _daemon_lock = match daemon::try_acquire_lock(&daemon::lock_path(&path)) {
                Ok(Some(guard)) => Some(guard),
                Ok(None) => {
                    eprintln!(
                        "Daemon already running for {} — duplicate _serve exiting",
                        path.display()
                    );
                    return Ok(());
                }
                Err(e) => {
                    // A filesystem error on the lockfile shouldn't take the
                    // daemon down — fall back to running unlocked.
                    eprintln!("Warning: daemon lock unavailable ({e}); continuing unlocked");
                    None
                }
            };
            // Background daemon: run at lower OS priority so its indexing/embedding
            // yields to foreground work (editor, builds) under CPU contention.
            nice_self();
            run_mcp_server(args, path, "none".to_string(), no_watch, true).await
        }
        "stop" => {
            let pid_path = sock.with_extension("pid");
            if let Ok(contents) = std::fs::read_to_string(&pid_path)
                && let Ok(pid) = contents.trim().parse::<u32>()
            {
                eprintln!("Stopping daemon (pid {})", pid);
                let _ = std::fs::remove_file(&pid_path);
                let _ = std::fs::remove_file(&sock);
                send_sigterm(pid);
                return Ok(());
            }
            eprintln!("No daemon found for {}", path.display());
            Ok(())
        }
        "status" => {
            if daemon::is_alive(&sock) {
                let pid_path = sock.with_extension("pid");
                let pid = std::fs::read_to_string(&pid_path)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| "?".to_string());
                eprintln!("Daemon running (pid {}, {})", pid, sock.display());
            } else {
                eprintln!("Daemon not running for {}", path.display());
                eprintln!("  Start with: gng daemon start -p {}", path.display());
            }
            Ok(())
        }
        "line" => {
            // Compact one-line status for Claude Code's statusLine. Never
            // errors out — statusLine must not break the user's prompt.
            // If stdin is piped JSON (Claude Code's statusLine input), use
            // its cwd; otherwise fall back to the -p flag.
            let resolved = read_cwd_from_stdin().unwrap_or(path);
            print!("{}", daemon_health::status_line(&resolved));
            Ok(())
        }
        _ => {
            anyhow::bail!(
                "Unknown daemon action '{}'. Use: start | stop | status | line",
                action
            );
        }
    }
}

/// Try to read Claude Code's statusLine input JSON from stdin and extract
/// the working directory. Returns None when stdin is a TTY, empty, or not
/// parseable — caller falls back to the CLI -p flag.
fn read_cwd_from_stdin() -> Option<PathBuf> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return None;
    }
    let mut buf = String::new();
    use std::io::Read;
    if std::io::stdin().read_to_string(&mut buf).is_err() || buf.trim().is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&buf).ok()?;
    // Claude Code statusLine payload variants: workspace.current_dir or top-level cwd.
    let cwd = v
        .pointer("/workspace/current_dir")
        .and_then(|x| x.as_str())
        .or_else(|| v.get("cwd").and_then(|x| x.as_str()))?;
    Some(PathBuf::from(cwd))
}

fn send_sigterm(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-15", &pid.to_string()])
        .status();
}

async fn run_login(key: Option<String>, no_browser: bool) -> Result<()> {
    if let Some(k) = key {
        return apply_key(k.trim().to_string()).await;
    }

    // If already authenticated, show current status and exit unless they want to switch.
    {
        let cache = license::LicenseCache::load();
        if cache.is_authenticated() {
            let account = if cache.email.is_empty() {
                "unknown account".to_string()
            } else {
                cache.email.clone()
            };
            let tier_label = match cache.tier {
                license::Tier::Free => "FREE",
                license::Tier::Pro => "PRO",
                license::Tier::Team => "TEAM",
            };
            println!("Already logged in as {account} ({tier_label}).");
            println!("Run `gng whoami` to see full details.");
            println!("Run `gng logout` first if you want to switch accounts.");
            return Ok(());
        }
    }

    // Browser device flow.
    let device_hint = format!(
        "{}-{} gng {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        env!("CARGO_PKG_VERSION")
    );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;

    #[derive(serde::Deserialize)]
    struct StartResp {
        code: String,
        verification_url: String,
        // Optional for back-compat with older servers; new servers always send it.
        #[serde(default)]
        polling_secret: String,
    }

    let start: StartResp = client
        .post("https://api.ganglia.dev/auth/device/start")
        .json(&serde_json::json!({ "device_hint": device_hint }))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Could not reach api.ganglia.dev: {e}"))?
        .error_for_status()?
        .json()
        .await?;

    println!();
    println!("Open this URL in your browser:");
    println!("  {}", start.verification_url);
    println!();
    println!("Verification code: {}", start.code);
    println!("(Paste this code on the page when asked.)");
    println!();

    if !no_browser {
        let _ = open::that_detached(&start.verification_url);
    }

    println!("Waiting for authorization (Ctrl-C to cancel)...");

    // Poll every 2s for up to 10 min
    #[derive(serde::Deserialize)]
    struct PollResp {
        status: String,
        license_key: Option<String>,
        email: Option<String>,
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("Timed out waiting for authorization. Run `gng login` again.");
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        // X-Poll-Secret binds this poll to the CLI process that initiated /start.
        // Without it, even a leaked code cannot harvest the license_key.
        // The secret stays in process memory; we never log or persist it.
        let mut req = client.get(format!(
            "https://api.ganglia.dev/auth/device/poll?code={}",
            start.code
        ));
        if !start.polling_secret.is_empty() {
            req = req.header("X-Poll-Secret", &start.polling_secret);
        }
        let poll: PollResp = req.send().await?.json().await?;

        match poll.status.as_str() {
            "pending" => continue,
            "expired" => anyhow::bail!("Device code expired. Run `gng login` again."),
            "approved" => {
                let key = poll.license_key.unwrap_or_default();
                if key.is_empty() {
                    anyhow::bail!("Server approved but returned no license key.");
                }
                println!();
                if let Some(email) = poll.email {
                    println!("Authorized as {email}");
                }
                return apply_key(key).await;
            }
            other => anyhow::bail!("Unknown status from server: {other}"),
        }
    }
}

async fn apply_key(key: String) -> Result<()> {
    if key.is_empty() {
        anyhow::bail!("Empty license key.");
    }
    // Catch users pasting a third-party memos-format key (mpg-…) into `gng login`.
    // Activation keys come from ganglia.dev/dashboard, never start with mpg-.
    if key.starts_with("mpg-") {
        anyhow::bail!(
            "That looks like an internal memory key, not a Ganglia activation key. \
             Get your activation key from https://ganglia.dev/dashboard or run \
             `gng login` (no arg) for the browser flow."
        );
    }
    let mut cache = license::LicenseCache::from_key(key, license::Tier::Free);
    cache.save();
    cache.revalidate().await;

    if cache.key.is_empty() {
        anyhow::bail!(
            "License key rejected by the server. Visit https://ganglia.dev/signup \
             or `gng login` for the browser flow."
        );
    }

    let tier_label = match cache.tier {
        license::Tier::Free => "FREE (public beta)",
        license::Tier::Pro => "PRO",
        license::Tier::Team => "TEAM",
    };

    let tail: String = cache
        .key
        .chars()
        .rev()
        .take(8)
        .collect::<String>()
        .chars()
        .rev()
        .collect();

    println!("\n✓ Ganglia activated");
    println!("  Tier:   {tier_label}");
    println!("  Key:    ••••••••-{tail}");
    println!();
    println!("Next steps:");
    println!("  1. cd your-project && gng init   # set up project config + MCP + hooks");
    println!("  2. Restart your AI client         # picks up MCP server + new key");

    // Refresh every detected client's MCP entry so it tracks the latest
    // binary path / args. Cloud-memory key is embedded — no env to forward.
    let _ = register_mcp_server_all();
    Ok(())
}

fn run_logout() -> Result<()> {
    license::LicenseCache::clear();
    println!("Logged out. `~/.gng/axon.bin` removed.");
    println!("Run `gng login <key>` with another key to reactivate.");
    Ok(())
}

async fn run_whoami() {
    let mut cache = license::LicenseCache::load();
    // Always hit the server on `whoami` — it's an interactive command and
    // users expect fresh state (e.g. after revoking from the dashboard).
    if !cache.key.is_empty() {
        cache.revalidate().await;
    }
    if cache.key.is_empty() {
        println!("Not logged in.");
        println!();
        println!("Sign up:  https://ganglia.dev/signup");
        println!("Then run: gng login");
        return;
    }
    let tier_label = match cache.tier {
        license::Tier::Free => "FREE (public beta)",
        license::Tier::Pro => "PRO",
        license::Tier::Team => "TEAM",
    };
    let tail: String = cache
        .key
        .chars()
        .rev()
        .take(8)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    println!("Ganglia — activated");
    if !cache.email.is_empty() {
        println!("  Account:  {}", cache.email);
    } else {
        println!("  Account:  (unknown — run `gng login` to refresh)");
    }
    println!("  Tier:     {}", tier_label);
    println!("  Key:      ••••••••-{}", tail);
    println!("  Status:   {}", cache.status);
    println!("  Device:   {}", license::machine_fingerprint_short());
    println!();
    println!("  Dashboard: https://ganglia.dev/dashboard");
}

fn fmt_with_commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

fn fmt_resets_in(period_end: &str) -> String {
    use chrono::{DateTime, Utc};
    let Ok(end) = DateTime::parse_from_rfc3339(period_end) else {
        return "—".to_string();
    };
    let now = Utc::now();
    let diff = end.with_timezone(&Utc).signed_duration_since(now);
    let secs = diff.num_seconds();
    if secs <= 0 {
        return "now".to_string();
    }
    let days = diff.num_days();
    if days >= 1 {
        return if days == 1 {
            "1 day".to_string()
        } else {
            format!("{days} days")
        };
    }
    let hours = diff.num_hours();
    if hours >= 1 {
        return if hours == 1 {
            "1 hour".to_string()
        } else {
            format!("{hours} hours")
        };
    }
    let mins = diff.num_minutes().max(1);
    format!("{mins} min")
}

fn fmt_period_range(start: Option<&str>, end: Option<&str>) -> String {
    use chrono::DateTime;
    let s = start
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "—".to_string());
    let e = end
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "—".to_string());
    format!("{s} → {e}")
}

/// Print the local per-tool usage tally, least-used first — the scope-cut
/// candidate list. Backed by `~/.gng/usage/tool-usage.json`, written by the usage
/// reporter on each successful flush.
fn run_tool_usage() {
    let counts = usage_reporter::read_local_usage();
    if counts.is_empty() {
        println!("No local tool-usage data yet.");
        println!(
            "Counts accumulate as you use the MCP tools; a licensed session flushes every ~5 min."
        );
        println!("File: ~/.gng/usage/tool-usage.json");
        return;
    }
    let mut rows: Vec<(&String, &u64)> = counts.iter().collect();
    rows.sort_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)));
    let total: u64 = counts.values().sum();
    let width = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(4).max(4);
    println!("Per-tool usage · least-used first (your scope-cut candidates)");
    println!();
    for (tool, n) in &rows {
        let pct = if total > 0 {
            (**n as f64) * 100.0 / total as f64
        } else {
            0.0
        };
        println!("  {tool:<width$}  {n:>8}  {pct:>5.1}%");
    }
    println!();
    println!("  {} tools seen · {} total calls", rows.len(), total);
    println!(
        "  Tools you never call won't appear — diff against the MCP tools/list to find the zeros."
    );
}

async fn run_usage() -> Result<()> {
    let cache = license::LicenseCache::load();
    if cache.key.is_empty() {
        println!("Not activated.");
        println!("Sign up: https://ganglia.dev/signup");
        println!("Then:    gng login <your-key>");
        return Ok(());
    }

    let status = match license::fetch_status(&cache.key).await {
        Ok(s) => s,
        Err(_) => {
            eprintln!("Could not reach the account service. Try again in a moment.");
            std::process::exit(1);
        }
    };

    if !status.valid {
        eprintln!("Could not reach the account service. Try again in a moment.");
        std::process::exit(1);
    }

    let tier_label: String = match status.tier.as_str() {
        "pro" => "PRO".to_string(),
        "team" => "TEAM".to_string(),
        "free" => "FREE (public beta)".to_string(),
        other if !other.is_empty() => other.to_uppercase(),
        _ => "FREE (public beta)".to_string(),
    };

    let account = if cache.email.is_empty() {
        "(unknown — run `gng login` to refresh)".to_string()
    } else {
        cache.email.clone()
    };

    println!("Ganglia — usage this period");
    println!();
    println!("  Account:   {account}");
    println!("  Tier:      {tier_label}");
    println!("  Status:    {}", cache.status);
    println!();

    if status.quota == 0 {
        println!(
            "  Used:      {} tokens (free tier — no quota during beta)",
            fmt_with_commas(status.tokens_used)
        );
        println!("  Remaining: unlimited");
    } else {
        let pct = (status.tokens_used as f64 / status.quota as f64 * 100.0).round() as u64;
        println!(
            "  Used:      {} / {} tokens ({}%)",
            fmt_with_commas(status.tokens_used),
            fmt_with_commas(status.quota),
            pct
        );
        println!("  Remaining: {} tokens", fmt_with_commas(status.remaining));
    }

    println!(
        "  Period:    {}",
        fmt_period_range(status.period_start.as_deref(), status.period_end.as_deref())
    );
    if let Some(end) = status.period_end.as_deref() {
        println!("  Resets in: {}", fmt_resets_in(end));
    }

    println!();
    println!("  Dashboard: https://ganglia.dev/dashboard");
    Ok(())
}

/// Grouped command overview shown when `gng` runs with no subcommand.
/// The bare `gng` screen. Deliberately short: the handful of commands a user
/// actually runs, plus a pointer to the docs and to the full `--help`. The long
/// tail of advanced/internal commands stays available via `gng --help` and
/// `gng <command> --help` — it just doesn't clutter the first thing people see.
fn print_command_overview() {
    println!("Ganglia — code graph + MCP server for AI coding assistants");
    println!();
    println!("Usage: gng <COMMAND> [OPTIONS]");
    println!();
    println!("COMMON COMMANDS");
    println!("  init        Set up Ganglia in a project (config + CLAUDE.md)");
    println!("  install     Install the MCP server into Claude Code");
    println!("  login       Activate this machine with your license key");
    println!("  whoami      Show your account and license tier");
    println!("  usage       Show token usage and subscription details");
    println!("  dashboard   Open the project dashboard in your browser");
    println!("  conductor   Detect semantic conflicts across branches/worktrees");
    println!("  recall      Browse and search your saved memory");
    println!("  update      Update gng to the latest release");
    println!();
    println!("  gng <command> --help   details for a command");
    println!("  gng --help             every command, including advanced ones");
    println!("  Docs                   https://ganglia.dev/docs");
}

fn print_tools() {
    println!("Ganglia MCP tools");
    println!("These tools are available through your AI client via MCP.\n");

    println!("CORE:");
    println!("  code_overview      Project stats and health");
    println!("  code_structure     Browse file/function tree");
    println!("  code_files         List all indexed files");
    println!("  code_toc           Table of contents (files + symbols)");
    println!("  code_search        Find functions by name");
    println!("  code_grep          Search code content with pattern");
    println!("  code_get           Get full function/class code");
    println!("  code_signature     Get function signature");
    println!();
    println!("NAVIGATION:");
    println!("  code_context       Function + callers + callees");
    println!("  code_callers       Find who calls a function");
    println!("  code_callees       Find what a function calls");
    println!("  code_related       Symbol + callers + callees + siblings");
    println!("  code_trace         Full call chain (entry → exit)");
    println!("  code_imports       Who imports this module?");
    println!();
    println!("ANALYSIS:");
    println!("  code_summary       Full project overview");
    println!("  code_map           ASCII architecture diagram");
    println!("  code_hotspots      Most called/complex/large code");
    println!("  code_dead          Find unreachable code (no callers)");
    println!("  code_diff_context  Git diff + affected callers");
    println!("  code_changelog     Function-level git history");
    println!("  code_error_context Code around error line");
    println!();
    println!("SCHEMA & ROUTING:");
    println!("  code_schema        DB schema from ORM (Drizzle/Prisma)");
    println!("  code_route         HTTP route → handler mapping");
    println!("  code_env           Environment variable usage");
    println!("  code_type          Type/interface definitions");
    println!();
    println!("SEMANTIC ANALYSIS:");
    println!("  code_rename_symbol Find all rename locations (dry_run preview)");
    println!("  code_impact        What breaks if I change this? (severity scores)");
    println!("  code_worktree_conflicts  Semantic conflicts vs other worktrees/refs");
    println!("  code_claim_symbol  Advisory soft-lock a symbol you're editing");
    println!("  code_route_trace   HTTP route → controller → service → DB");
    println!("  code_type_usages   Find all places a type is used");
    println!();
    println!("FEEDBACK LOOP:");
    println!("  code_build         Build/compile (errors + impact analysis on failures)");
    println!("  code_test          Run tests (failures mapped to functions)");
    println!("  code_lint          Lint (warnings mapped to functions)");
    println!("  code_exec          Run command with timeout");
    println!();
    println!("KNOWLEDGE (graph-backed):");
    println!(
        "  code_knowledge     Persistent notes + Smelt engine. KNOWLEDGE/INSIGHT nodes in the project graph."
    );
    println!("                     Actions: save, read, search, list, delete,");
    println!("                              smelt (prose → graph-linked insights via LLM),");
    println!("                              smelt_recall, smelt_prune, smelt_stats");
    println!();
    println!(
        "  gng smelt \"text\"    CLI wrapper for Smelt — extract structured triples from prose."
    );
    println!("                     Runs via MemOS (free LLM) or Ollama. Dedup via content hash.");
    println!("                     Flags: --stats, --prune, --min-confidence <f>, --days <n>");
    println!();
    println!("PATTERN DETECTION (break AI default patterns):");
    println!("  code_patterns      Auto-detect project patterns from actual codebase scanning.");
    println!(
        "                     Detects: framework, styling, UI lib, state, i18n, testing, ORM,"
    );
    println!("                     naming convention, directory structure.");
    println!(
        "                     Options: write=true (save as KNOWLEDGE nodes), claudemd=true (append to CLAUDE.md)"
    );
    println!(
        "  code_rules         Get project rules filtered by scope. 80-90% fewer tokens than full CLAUDE.md."
    );
    println!("                     Scopes: frontend, backend, testing, naming, structure, all");
    println!();
    println!("CROSS-SESSION MEMORY (Ganglia Cloud — AI's second brain):");
    println!(
        "  code_memory        Persistent memory — per-project KB auto-creation, 14 actions, auto-recall prompt"
    );
    println!(
        "  code_config        Read/write CLAUDE.md (global or local) — auto-saves changes to memory"
    );
    println!("                     Cloud memory is off until you set GL_MEMOS_KEY or GL_MEMOS_SELF_HOSTED.");
    println!();
    println!("SESSION & SMART (Layer 2, LLM-powered digests):");
    println!("  code_checkpoint    Save/restore session state in ~200 tokens (before /clear)");
    println!(
        "  code_smart_read    MemOS reads a function and returns a concise digest (80-90% tokens saved)"
    );
    println!("  code_smart_grep    Search + summarized answer across matches");
    println!("  code_smart_context Memory-first function understanding");
    println!("  code_smart_diff    Explain diff impact scoped to a question");
    println!(
        "                     Requires GL_SMART_READ=true and GL_MEMOS_KEY or GL_MEMOS_SELF_HOSTED"
    );
    println!();
    println!("UTILITIES:");
    println!("  code_quick         Natural language → auto-routes to best tool");
    println!("  code_test_for      Find tests for a function");
    println!("  code_annotate      Add persistent notes to functions");
    println!();
    println!("MULTI-PROJECT:");
    println!("  code_projects      List all known projects");
    println!("  code_switch_project  Switch to a different project");
    println!();
    println!("AUTONOMOUS AGENTS (OpenHands):");
    println!("  gng agent run lint-fix          Fix lint warnings autonomously");
    println!("  gng agent run dead-code         Remove unreachable code");
    println!("  gng agent run doc-gen           Generate documentation from graph");
    println!("  gng agent run review            Analyze diff + impact + tests");
    println!("  gng agent run knowledge-crawl   Explore codebase → populate knowledge");
    println!("  gng agent run test-gaps         Find untested code → write tests");
    println!("  gng agent run list              Show all presets");
    println!("  gng agent prompt \"do X\"         Run with custom prompt");
    println!();
    println!("Usage: MCP tools are called by Claude through MCP.");
    println!("       Agent presets require: uv, openhands-sdk, LLM_API_KEY");
    println!("       Run 'gng install --global' to enable MCP tools.");
}

fn run_tokens(input: String, show_toon: bool, model: String) -> Result<()> {
    use std::io::{self, Read};

    // Read input
    let text = if input == "-" {
        let mut buffer = String::new();
        io::stdin().read_to_string(&mut buffer)?;
        buffer
    } else if std::path::Path::new(&input).exists() {
        std::fs::read_to_string(&input)?
    } else {
        input
    };

    // Count tokens
    let token_count = tokens::count_tokens(&text);
    let fast_estimate = tokens::estimate_tokens_fast(&text);

    // Calculate cost
    let pricing = tokens::ModelPricing::from_model(&model);
    let cost = pricing.calculate_cost(token_count, 0);

    println!("Token Analysis");
    println!("==============\n");
    println!("Input length:    {} chars", text.len());
    println!("Token count:     {} tokens (tiktoken)", token_count);
    println!("Fast estimate:   {} tokens (~4 chars/token)", fast_estimate);
    println!("Model:           {}", model);
    println!("Est. input cost: ${:.6}", cost);

    // Try TOON conversion if requested or if input looks like JSON
    if show_toon || text.trim().starts_with('{') || text.trim().starts_with('[') {
        println!("\n--- TOON Comparison ---\n");

        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(json_value) => {
                let toon_text = toon::encode(&json_value, None);
                let toon_tokens = tokens::count_tokens(&toon_text);
                let savings = tokens::compare_savings(&text, &toon_text);

                println!("JSON tokens:     {}", token_count);
                println!("TOON tokens:     {}", toon_tokens);
                println!("Savings:         {}", savings);
                println!("\nTOON output:");
                println!("------------");
                // Truncate if too long
                if toon_text.len() > 500 {
                    println!("{}...", crate::mcp::safe_prefix(&toon_text, 500));
                } else {
                    println!("{}", toon_text);
                }
            }
            Err(e) => {
                println!("Could not convert to TOON: {}", e);
                println!("(Input may not be valid JSON)");
            }
        }
    }

    println!("\n--- Pricing Reference ---\n");
    println!("Model                 Input/1M    Output/1M");
    println!("Claude Opus 4         $15.00      $75.00");
    println!("Claude Sonnet 4       $3.00       $15.00");
    println!("Claude Haiku 3.5      $0.25       $1.25");

    Ok(())
}

async fn run_smelt(
    args: &Args,
    input: String,
    min_confidence: f64,
    prune: bool,
    stats_only: bool,
    max_days: u32,
) -> Result<()> {
    use std::io::{self, Read as IoRead};

    let path = PathBuf::from(".");
    let project_config = project::ProjectConfig::load_or_create(&path).await?;
    let graph_name = project_config.graph_name.clone();

    let config = config::Config {
        watch_path: path.clone(),
        redis_host: project_config.redis_host.clone(),
        redis_port: project_config.redis_port,
        graph_name,
        flush_interval_ms: args.flush_interval_ms,
        exclude_patterns: project_config.exclude_paths.clone(),
    };

    // Route to the configured backend (cozo default, falkor optional)
    let store = backend::open_store(&project_config.backend, &path, &config).await?;

    if stats_only {
        let (t1, t2, linked) = store.insight_stats().await?;
        println!("Smelt Statistics:");
        println!("  Tier 1 (high confidence, linked): {}", t1);
        println!("  Tier 2 (medium, stored):          {}", t2);
        println!("  Linked to code nodes:             {}", linked);
        println!("  Total insights:                   {}", t1 + t2);
        return Ok(());
    }

    if prune {
        let pruned = store.insight_prune(max_days, min_confidence).await?;
        let (t1, t2, linked) = store.insight_stats().await?;
        println!("Pruned {} stale insights", pruned);
        println!("Remaining: {} tier-1, {} tier-2, {} linked", t1, t2, linked);
        return Ok(());
    }

    // Read input text
    let text = if input == "-" {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        buf
    } else if std::path::Path::new(&input).exists() {
        std::fs::read_to_string(&input)?
    } else {
        input
    };

    if text.trim().is_empty() {
        eprintln!("No input text provided. Use: gng smelt \"text\" or echo text | gng smelt");
        return Ok(());
    }

    println!("Smelting {} chars of prose...", text.len());

    // Extract triples using MemOS proxy (routes to Ollama or cloud models)
    let self_hosted = std::env::var("GL_MEMOS_SELF_HOSTED").unwrap_or_default();
    let memos_url = match self_hosted.to_lowercase().as_str() {
        "true" | "1" | "yes" => "http://localhost:8000/product".to_string(),
        "" => "https://memos.memtensor.cn/api/openmem/v1".to_string(),
        custom => custom.to_string(), // treat as custom URL
    };
    // Embedded key as default; env var still wins for self-hosted/enterprise.
    let own_key = std::env::var("GL_MEMOS_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if own_key.is_none() && self_hosted.is_empty() {
        anyhow::bail!(
            "gng smelt sends text to a memory service. Set GL_MEMOS_KEY or GL_MEMOS_SELF_HOSTED first."
        );
    }
    let memos_key = own_key.unwrap_or_default();

    let is_local = std::env::var("GL_MEMOS_SELF_HOSTED").unwrap_or_default() == "true";

    let question = "Extract structured knowledge triples from this text. \
        Output ONLY a JSON array of objects with: \
        \"subject\" (exact code identifiers when present), \
        \"predicate\" (calls, returns, validates, stores, reads, depends_on, creates, handles, contains, imports, extends, implements), \
        \"object\" (target entity), \
        \"confidence\" (0.0-1.0). \
        Rules: 3-10 triples max, use exact function/class names, skip vague statements, \
        confidence >0.8 for explicit, 0.5-0.8 for inferred. Output ONLY the JSON array.";

    let query = format!("Question: {}\n\nCode/Data:\n{}", question, text);

    let system_prompt = "You are a knowledge extraction engine. Output ONLY valid JSON arrays of triples. No explanation, no markdown fences.";

    let payload = serde_json::json!({
        "user_id": "claude-code",
        "conversation_id": "cg-smelt-cli",
        "query": query,
        "system_prompt": system_prompt,
        "include_preference": false,
        "add_message_on_answer": false,
        "stream": false
    });

    // Determine endpoint (cloud vs self-hosted)
    let endpoint = if is_local { "/chat" } else { "/chat" };
    let url = format!("{}{}", memos_url, endpoint);

    let mut cmd = std::process::Command::new("curl");
    cmd.args([
        "-s",
        "-X",
        "POST",
        &url,
        "-H",
        "Content-Type: application/json",
    ]);
    if !is_local && !memos_key.is_empty() {
        cmd.args(["-H", &format!("Authorization: Token {}", memos_key)]);
    }
    cmd.args(["-d", &payload.to_string()]);

    let output = cmd.output()?;
    if !output.status.success() {
        eprintln!(
            "Cloud request failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let resp: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|e| {
        anyhow::anyhow!(
            "Invalid JSON from MemOS: {} — raw: {}",
            e,
            String::from_utf8_lossy(&output.stdout)
        )
    })?;

    let response = resp
        .get("answer")
        .or_else(|| resp.get("response"))
        .or_else(|| resp.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Parse triples from LLM response
    let cleaned = response
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    let start = cleaned.find('[');
    let end = cleaned.rfind(']');

    let triples: Vec<crate::store::SmeltTriple> = match (start, end) {
        (Some(s), Some(e)) if e >= s => serde_json::from_str(&cleaned[s..=e]).unwrap_or_default(),
        _ => {
            eprintln!("Failed to parse LLM response as JSON triples");
            eprintln!("Raw response: {}", crate::mcp::safe_prefix(response, 500));
            return Ok(());
        }
    };

    if triples.is_empty() {
        eprintln!("No triples extracted from input");
        return Ok(());
    }

    // Save to graph
    let source_hash = format!("{:x}", md5::compute(text.as_bytes()));
    let mut saved = 0;
    let mut skipped = 0;

    for triple in &triples {
        if triple.confidence < min_confidence {
            println!(
                "  SKIP ({}) --[{}]--> ({})  conf={:.2} [below threshold]",
                triple.subject, triple.predicate, triple.object, triple.confidence
            );
            continue;
        }
        match store.insight_save(triple, &source_hash).await {
            Ok(true) => {
                println!(
                    "  SAVE ({}) --[{}]--> ({})  conf={:.2}",
                    triple.subject, triple.predicate, triple.object, triple.confidence
                );
                saved += 1;
            }
            Ok(false) => {
                println!(
                    "  DEDUP ({}) --[{}]--> ({})",
                    triple.subject, triple.predicate, triple.object
                );
                skipped += 1;
            }
            Err(e) => eprintln!("  ERROR: {}", e),
        }
    }

    let (t1, t2, linked) = store.insight_stats().await?;
    println!("\nSmelted: {} saved, {} skipped", saved, skipped);
    println!(
        "Graph total: {} tier-1, {} tier-2, {} linked to code",
        t1, t2, linked
    );

    Ok(())
}

fn run_compress(input: String, mode: String, stats_only: bool) -> Result<()> {
    use std::io::{self, Read};

    // Read input
    let text = if input == "-" {
        let mut buffer = String::new();
        io::stdin().read_to_string(&mut buffer)?;
        buffer
    } else if std::path::Path::new(&input).exists() {
        std::fs::read_to_string(&input)?
    } else {
        input
    };

    // Parse compression mode
    let compress_mode = match mode.as_str() {
        "toon" => compress::CompressMode::Toon,
        "summarize" | "gemini" | "ollama" => compress::CompressMode::Summarize,
        "smart" | "auto" => compress::CompressMode::Smart,
        "minify" | "strip" => compress::CompressMode::Minify,
        _ => compress::CompressMode::Smart,
    };

    let compressor = compress::Compressor::new(compress_mode);
    let result = compressor.compress(&text);

    if stats_only {
        println!("Compression Stats");
        println!("=================\n");
        println!("Method:           {}", result.method);
        println!("Original tokens:  {}", result.original_tokens);
        println!("Compressed:       {}", result.compressed_tokens);
        println!("Savings:          {:.1}%", result.savings_percent());
    } else {
        println!("--- Compression Result ({}) ---", result.method);
        println!("Original:   {} tokens", result.original_tokens);
        println!(
            "Compressed: {} tokens ({:.1}% saved)\n",
            result.compressed_tokens,
            result.savings_percent()
        );
        println!("{}", result.output);
    }

    Ok(())
}

async fn run_install(global: bool, redis_port: u16, compress: String) -> Result<()> {
    use std::process::Command;

    let exe_path = std::env::current_exe()?;
    let exe_str = exe_path.to_string_lossy();
    let scope_label = if global {
        "global (all projects)"
    } else {
        "current project"
    };

    println!();
    println!("  Ganglia · MCP Install");
    println!();
    println!("  scope        {}", scope_label);
    println!("  compression  {}", compress);
    println!();

    // Remove any existing entry first — the current "ganglia" name AND the legacy
    // "code-graph" (since renamed) — ignoring errors.
    for name in ["ganglia", "code-graph"] {
        let mut remove_cmd = Command::new("claude");
        remove_cmd.arg("mcp").arg("remove");
        // Options before the positional <name> — see the note on `add` below.
        if global {
            remove_cmd.arg("--scope").arg("user");
        }
        remove_cmd.arg(name);
        let _ = remove_cmd.output();
    }

    // The server's own args go after `--`, and they must not contain `-p`:
    // claude scans the whole command line for its global `-p/--print` flag
    // before the `mcp add` subcommand parses, and that re-parse then rejects
    // our `--scope` ("error: unknown option '--scope'") no matter where the
    // flag sits. `gng mcp` takes the project path positionally (default "."),
    // so pass it as a bare `.` instead of `-p .`.
    let server_args: Vec<String> = vec![
        "--".into(),
        "--graph-port".into(),
        redis_port.to_string(),
        "mcp".into(),
        ".".into(),
        "--compress".into(),
        compress.clone(),
    ];
    // Where `--scope` itself may sit is also not stable across claude
    // releases — 2.1.x wants it after the positionals, older builds first —
    // so try both orders rather than betting the install on one.
    let scope: Vec<String> = if global {
        vec!["--scope".into(), "user".into()]
    } else {
        Vec::new()
    };
    let name_and_cmd: Vec<String> = vec!["ganglia".into(), exe_str.to_string()];

    let mut forms: Vec<Vec<String>> = Vec::new();
    // claude 2.1.x: flags sit between <commandOrUrl> and the `--` args tail.
    forms.push(
        [
            vec!["mcp".into(), "add".into()],
            name_and_cmd.clone(),
            scope.clone(),
            server_args.clone(),
        ]
        .concat(),
    );
    // Older builds: flags before the positionals.
    forms.push(
        [
            vec!["mcp".into(), "add".into()],
            scope.clone(),
            name_and_cmd,
            server_args,
        ]
        .concat(),
    );

    let mut registered = None;
    let mut last = None;
    for form in &forms {
        let result = Command::new("claude").args(form).output()?;
        if result.status.success() {
            // A zero exit with the flag echoed back inside the server's command
            // line means claude parsed it as an argument, not as the scope —
            // undo that registration and try the other order.
            let echoed = String::from_utf8_lossy(&result.stdout);
            if !(global && echoed.contains("--scope")) {
                registered = Some(result);
                break;
            }
            let mut undo = Command::new("claude");
            undo.arg("mcp").arg("remove");
            if global {
                undo.arg("--scope").arg("user");
            }
            let _ = undo.arg("ganglia").output();
        }
        last = Some(result);
    }

    if registered.is_some() {
        println!("  ✓  MCP server   registered (ganglia)");

        // Do NOT install any global hook. Ganglia is fully init-gated: all
        // enforcement is written per-project by `gng init`. We still sweep the
        // global settings file clean of hooks an older gng may have left behind.
        if let Err(e) = hooks::ensure_global_hooks() {
            eprintln!("  ·  (could not tidy ~/.claude/settings.json: {e})");
        }

        println!();
        println!("  Restart your AI client to activate.");
        println!("  Then: cd your-project && gng init   (installs per-project hooks)");
        println!();
    } else {
        let stderr = last
            .map(|o| String::from_utf8_lossy(&o.stderr).to_string())
            .unwrap_or_default();
        println!();
        if stderr.contains("command not found") || stderr.contains("not recognized") {
            eprintln!("  ✗  'claude' not found — install the CLI and add it to PATH.");
        } else {
            eprintln!("  ✗  Installation failed: {}", stderr.trim());
            eprintln!();
            eprintln!("  Register the server directly instead (writes ~/.claude.json):");
            eprintln!("    {exe_str} register");
        }
        println!();
        std::process::exit(1);
    }

    Ok(())
}

async fn run_uninstall(global: bool) -> Result<()> {
    use std::process::Command;

    println!("Uninstalling the Ganglia MCP server...");
    println!(
        "  Scope: {}",
        if global { "global" } else { "current project" }
    );

    // Remove the current "ganglia" name AND the legacy "code-graph" (renamed). A
    // server that isn't registered counts as already-removed, so uninstall never
    // fails just because the name changed or it was never installed.
    let mut removed = false;
    for name in ["ganglia", "code-graph"] {
        let mut cmd = Command::new("claude");
        cmd.arg("mcp").arg("remove");
        // Flags before the positional <name> (matches the fixed `add` ordering).
        if global {
            cmd.arg("--scope").arg("user");
        }
        cmd.arg(name);
        if let Ok(output) = cmd.output()
            && output.status.success()
        {
            removed = true;
        }
    }

    if removed {
        println!("\n✓ MCP server uninstalled.");
    } else {
        println!("\n✓ MCP server was not registered (nothing to remove).");
    }
    match hooks::run(true, false) {
        Ok(()) => println!("✓ Memory hooks removed"),
        Err(e) => eprintln!("  Warning: could not remove memory hooks: {e}"),
    }

    Ok(())
}

async fn run_list() -> Result<()> {
    let registry = project::ProjectRegistry::load().await.unwrap_or_default();
    let projects = registry.list();

    if projects.is_empty() {
        println!("No projects registered yet.");
        println!("\nIndex a project with:");
        println!("  gng watch /path/to/project");
        return Ok(());
    }

    println!("Known projects:\n");
    println!("{:>3}  {:<25} {:<40} {:>8}", "#", "NAME", "PATH", "NODES");
    println!("{}", "-".repeat(80));

    for (i, project) in projects.iter().enumerate() {
        let path_str = project.path.to_string_lossy();
        let short_path = if path_str.len() > 38 {
            format!(
                "...{}",
                &path_str[crate::mcp::floor_char_boundary(&path_str, path_str.len() - 35)..]
            )
        } else {
            path_str.to_string()
        };

        let nodes = project
            .nodes
            .map(|n| n.to_string())
            .unwrap_or("-".to_string());

        println!(
            "{:>3}  {:<25} {:<40} {:>8}",
            i + 1,
            crate::mcp::safe_prefix(&project.name[..], 25),
            short_path,
            nodes
        );
    }

    println!("\nCommands:");
    println!("  gng dashboard 1        # Open dashboard for project #1");
    println!("  gng dashboard myproj   # Open by name");
    println!("  gng forget 1           # Remove from list");

    Ok(())
}

async fn run_dashboard(args: &Args, project_query: String, port: u16) -> Result<()> {
    let registry = project::ProjectRegistry::load().await.unwrap_or_default();

    let entry = registry.find(&project_query).ok_or_else(|| {
        anyhow::anyhow!(
            "Project '{}' not found. Run 'gng list' to see known projects.",
            project_query
        )
    })?;

    println!("Opening dashboard for '{}'", entry.name);
    println!("  Path: {}", entry.path.display());
    println!("  URL:  http://localhost:{}", port);

    let project_config = project::ProjectConfig::load_or_create(&entry.path).await?;

    let config = config::Config {
        watch_path: entry.path.clone(),
        redis_host: args.redis_host.clone(),
        redis_port: entry.redis_port,
        graph_name: entry.graph_name.clone(),
        flush_interval_ms: args.flush_interval_ms,
        exclude_patterns: project_config.exclude_paths.clone(),
    };

    let store = backend::open_store(&project_config.backend, &entry.path, &config)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Could not open project graph: {e}\n\n\
                 If `gng watch` is running on this project, stop it first — \
                 the local graph file is held by the watcher process."
            )
        })?;

    server::run_server(config, store, port).await?;

    Ok(())
}

async fn run_forget(project_query: String) -> Result<()> {
    let mut registry = project::ProjectRegistry::load().await.unwrap_or_default();

    // Find the project first to show name
    let entry = registry.find(&project_query).cloned();

    if let Some(entry) = entry {
        registry.remove(&entry.path).await?;
        println!("Removed '{}' from project list.", entry.name);
        println!("  (Remote graph data was NOT deleted)");
    } else {
        eprintln!("Project '{}' not found.", project_query);
        eprintln!("Run 'gng list' to see known projects.");
    }

    Ok(())
}

async fn run_agent(action: &AgentCommands) -> Result<()> {
    use agent::{Orchestrator, Task, TaskPriority, TaskType, orchestrator::OrchestratorConfig};

    match action {
        AgentCommands::Start { path, wal_dir } => {
            info!("Starting agent orchestrator...");
            info!("Project path: {:?}", path);

            let config = OrchestratorConfig {
                wal_dir: wal_dir
                    .clone()
                    .unwrap_or_else(|| path.join(".code-graph/wal")),
                ..Default::default()
            };

            let orchestrator = Orchestrator::new(config)?;

            // Recover any incomplete tasks from WAL
            if let Err(e) = orchestrator.recover_from_wal().await {
                tracing::warn!("WAL recovery warning: {}", e);
            }

            println!("Agent orchestrator started.");
            println!("  WAL: {:?}", orchestrator.config.wal_dir);
            println!("\nCommands:");
            println!("  gng agent submit 'task name' -t implement");
            println!("  gng agent status");
            println!("  gng agent worker");

            // Start the orchestrator main loop
            orchestrator.run().await;

            Ok(())
        }

        AgentCommands::Submit {
            name,
            description,
            task_type,
            priority,
            depends_on,
            input,
        } => {
            let tt = match task_type.to_lowercase().as_str() {
                "plan" => TaskType::Plan,
                "implement" => TaskType::Implement,
                "test" => TaskType::Test,
                "review" => TaskType::Review,
                "debug" => TaskType::Debug,
                "research" => TaskType::Research,
                "transform" => TaskType::Transform,
                "deliberation" | "deliberate" => TaskType::Deliberation,
                "validate" => TaskType::Validate,
                other => TaskType::Custom(other.to_string()),
            };

            let prio = match priority.to_lowercase().as_str() {
                "low" => TaskPriority::Low,
                "normal" => TaskPriority::Normal,
                "high" => TaskPriority::High,
                "critical" => TaskPriority::Critical,
                _ => TaskPriority::Normal,
            };

            let mut task = Task::new(name, description.as_deref().unwrap_or(name))
                .with_type(tt)
                .with_priority(prio);

            // Parse dependencies
            if let Some(deps) = depends_on {
                for dep_id in deps.split(',').map(|s| s.trim()) {
                    if !dep_id.is_empty() {
                        task = task.with_dependency(
                            dep_id.to_string(),
                            agent::task::DependencyType::BlockedBy,
                        );
                    }
                }
            }

            // Parse input JSON
            if let Some(input_json) = input {
                match serde_json::from_str(input_json) {
                    Ok(v) => task = task.with_input(v),
                    Err(e) => {
                        eprintln!("Warning: Invalid input JSON: {}", e);
                    }
                }
            }

            println!("Task created:");
            println!("  ID: {}", task.id);
            println!("  Name: {}", task.name);
            println!("  Type: {:?}", task.task_type);
            println!("  Priority: {:?}", task.priority);
            println!("  State: {:?}", task.state());

            if !task.dependencies.is_empty() {
                println!("  Dependencies: {}", task.dependencies.len());
            }

            // Note: In a real implementation, we'd send this to a running orchestrator
            // via IPC, queue, or shared state. For now, just print the task.
            println!("\n[Task would be submitted to running orchestrator]");

            Ok(())
        }

        AgentCommands::Status { task_id, history } => {
            if let Some(id) = task_id {
                println!("Task Status: {}", id);
                println!("  [Would query orchestrator for task details]");

                if *history {
                    println!("\nState History:");
                    println!("  [Would show FSM transition history]");
                }
            } else {
                println!("All Tasks:");
                println!(
                    "{:>4}  {:<36}  {:<12}  {:<10}  {:<10}",
                    "#", "ID", "STATE", "PRIORITY", "TYPE"
                );
                println!("{}", "-".repeat(80));
                println!("  [Would list all tasks from orchestrator]");
            }

            Ok(())
        }

        AgentCommands::Worker {
            id,
            concurrency,
            types,
        } => {
            let worker_id = id
                .clone()
                .unwrap_or_else(|| format!("worker-{}", &uuid::Uuid::new_v4().to_string()[..8]));

            info!("Starting worker: {}", worker_id);
            info!("Concurrency: {}", concurrency);

            if let Some(t) = &types {
                info!("Task types: {}", t);
            }

            println!("Worker {} started.", worker_id);
            println!("  Concurrency: {}", concurrency);
            println!("  Types: {}", types.as_deref().unwrap_or("all"));
            println!("\nWaiting for tasks...");
            println!("  [Worker would connect to orchestrator and claim tasks]");

            // In a real implementation, this would:
            // 1. Register with the orchestrator
            // 2. Start claiming tasks matching the filter
            // 3. Execute tasks and report results

            Ok(())
        }

        AgentCommands::List { state, agent } => {
            println!("Task List");

            if let Some(s) = &state {
                println!("  Filter: state={}", s);
            }
            if let Some(a) = &agent {
                println!("  Filter: agent={}", a);
            }

            println!(
                "\n{:>4}  {:<36}  {:<12}  {:<10}  {:<15}",
                "#", "ID", "STATE", "PRIORITY", "NAME"
            );
            println!("{}", "-".repeat(85));

            println!("  [Would list tasks from orchestrator]");

            Ok(())
        }

        AgentCommands::Health { fix } => {
            #[allow(unused_imports)]
            use agent::{CascadeDetector, InvariantChecker, LivelockDetector};

            println!("Running health checks...\n");

            // These would run against actual orchestrator state
            println!("1. Invariant Check");
            println!("   [Would check for orphaned tasks, circular deps, etc.]");

            println!("\n2. Cascade Detection");
            println!("   [Would check for failure cascades]");

            println!("\n3. Livelock Detection");
            println!("   [Would check for tasks stuck in retry loops]");

            println!("\n4. Zombie Detection");
            println!("   [Would check for tasks with no progress]");

            if *fix {
                println!("\nAuto-fix mode: [Would attempt to fix detected issues]");
            } else {
                println!("\nRun with --fix to auto-repair issues.");
            }

            Ok(())
        }

        AgentCommands::Run {
            preset,
            path,
            model,
            dry_run,
            output,
        } => {
            let agents_dir = get_agents_dir();

            if preset == "list" {
                let status = std::process::Command::new("uv")
                    .args([
                        "run",
                        "--project",
                        &agents_dir,
                        "python",
                        &format!("{}/runner.py", agents_dir),
                        "list",
                    ])
                    .status();
                match status {
                    Ok(s) if s.success() => {}
                    Ok(s) => {
                        eprintln!("Agent runner exited with code: {:?}", s.code());
                    }
                    Err(e) => {
                        eprintln!(
                            "Failed to run agent. Is 'uv' installed?\n  Install: curl -LsSf https://astral.sh/uv/install.sh | sh\n  Error: {}",
                            e
                        );
                    }
                }
                return Ok(());
            }

            let mut cmd_args = vec![
                "run".to_string(),
                "--project".to_string(),
                agents_dir.clone(),
                "python".to_string(),
                format!("{}/runner.py", agents_dir),
                "run".to_string(),
                preset.clone(),
                "-p".to_string(),
                path.to_string_lossy().to_string(),
            ];
            if let Some(m) = model {
                cmd_args.extend(["--model".to_string(), m.clone()]);
            }
            if *dry_run {
                cmd_args.push("--dry-run".to_string());
            }
            if let Some(o) = output {
                cmd_args.extend(["-o".to_string(), o.to_string_lossy().to_string()]);
            }

            let status = std::process::Command::new("uv").args(&cmd_args).status();
            match status {
                Ok(s) if s.success() => {}
                Ok(s) => {
                    eprintln!("Agent exited with code: {:?}", s.code());
                }
                Err(e) => {
                    eprintln!(
                        "Failed to run agent. Is 'uv' installed?\n  Install: curl -LsSf https://astral.sh/uv/install.sh | sh\n  Error: {}",
                        e
                    );
                }
            }
            Ok(())
        }

        AgentCommands::Prompt {
            prompt,
            path,
            model,
            dry_run,
        } => {
            let agents_dir = get_agents_dir();

            let mut cmd_args = vec![
                "run".to_string(),
                "--project".to_string(),
                agents_dir.clone(),
                "python".to_string(),
                format!("{}/runner.py", agents_dir),
                "prompt".to_string(),
                prompt.clone(),
                "-p".to_string(),
                path.to_string_lossy().to_string(),
            ];
            if let Some(m) = model {
                cmd_args.extend(["--model".to_string(), m.clone()]);
            }
            if *dry_run {
                cmd_args.push("--dry-run".to_string());
            }

            let status = std::process::Command::new("uv").args(&cmd_args).status();
            match status {
                Ok(s) if s.success() => {}
                Ok(s) => {
                    eprintln!("Agent exited with code: {:?}", s.code());
                }
                Err(e) => {
                    eprintln!(
                        "Failed to run agent. Is 'uv' installed?\n  Install: curl -LsSf https://astral.sh/uv/install.sh | sh\n  Error: {}",
                        e
                    );
                }
            }
            Ok(())
        }

        AgentCommands::Deliberate {
            task,
            confidence,
            agreement,
            max_rounds,
            simulate,
        } => {
            use agent::{
                ConsensusStatus, DeliberationRouter, DomainDetector, ExpertOpinion, ExpertSelector,
                Task, TaskType,
            };

            println!("Starting deliberation session...\n");
            println!("Task: {}", task);
            println!("Confidence threshold: {:.0}%", confidence * 100.0);
            println!("Agreement threshold: {:.0}%", agreement * 100.0);
            println!("Max rounds: {}", max_rounds);
            println!();

            // Create task
            let deliberation_task = Task::new(task, task).with_type(TaskType::Deliberation);

            // Detect domains
            let detector = DomainDetector::new();
            let domains = detector.detect(&deliberation_task);

            println!("Detected domains:");
            for domain in &domains {
                println!(
                    "  - {} ({:.0}% confidence)",
                    domain.name,
                    domain.confidence * 100.0
                );
                println!("    Keywords: {}", domain.keywords.join(", "));
            }
            println!();

            // Select experts
            let selector = ExpertSelector::new();
            let experts = selector.select(&domains);

            println!("Selected experts:");
            for (expert, score) in &experts {
                println!("  - {} ({:.0}% relevance)", expert.name(), score * 100.0);
            }
            println!();

            // Create router and start session
            let mut router = DeliberationRouter::new()
                .with_thresholds(*confidence, *agreement)
                .with_max_rounds(*max_rounds);

            let session_id = router
                .start_session(&deliberation_task)
                .map_err(|e| anyhow::anyhow!("Failed to start session: {}", e))?;

            println!("Session ID: {}", session_id);

            if *simulate {
                println!("\n--- Simulation Mode ---\n");

                // Simulate expert opinions
                let pending = router.get_pending_experts(&session_id);

                for expert in pending {
                    println!("Expert {:?} analyzing...", expert);

                    let opinion = ExpertOpinion::new(expert)
                        .with_understanding(format!(
                            "Task '{}' requires {} expertise",
                            task,
                            expert.name()
                        ))
                        .with_approach(format!(
                            "Recommended approach from {} perspective",
                            expert.name()
                        ))
                        .with_confidence(0.85 + (rand_simple() * 0.15))
                        .agree_with("previous", true);

                    let status = router
                        .submit_opinion(&session_id, opinion)
                        .map_err(|e| anyhow::anyhow!("Failed to submit opinion: {}", e))?;

                    println!("  Confidence: {:.0}%", 85.0 + rand_simple() * 15.0);
                    println!("  Status: {:?}", status);

                    match status {
                        ConsensusStatus::Reached => {
                            println!("\n✓ Consensus reached!");
                            break;
                        }
                        ConsensusStatus::Deadlock => {
                            println!("\n✗ Deadlock - experts cannot agree");
                            break;
                        }
                        ConsensusStatus::Timeout => {
                            println!("\n✗ Timeout - too many rounds");
                            break;
                        }
                        _ => {}
                    }
                }

                // Show result
                if let Some(session) = router.get_session(&session_id)
                    && let Some(result) = &session.result
                {
                    println!("\n--- Synthesis ---");
                    println!("Understanding: {}", result.understanding);
                    println!("Approaches: {}", result.approaches.len());
                    for (i, approach) in result.approaches.iter().enumerate() {
                        println!("  {}. {}", i + 1, approach);
                    }
                    println!("Concerns: {}", result.concerns.len());
                    println!("Confidence: {:.0}%", result.confidence * 100.0);
                    println!("Experts consulted: {}", result.expert_count);
                    println!("Rounds: {}", result.rounds);
                }
            } else {
                println!("\nDeliberation session created.");
                println!(
                    "Pending experts: {:?}",
                    router.get_pending_experts(&session_id)
                );
                println!("\nIn production, LLM agents would now submit opinions.");
            }

            Ok(())
        }
    }
}

/// Find the agents/ directory relative to the gng binary or source
fn get_agents_dir() -> String {
    // 1. Check next to the binary (installed via install.sh)
    if let Ok(exe) = std::env::current_exe() {
        let beside_bin = exe.parent().unwrap().join("../share/cg/agents");
        if beside_bin.exists() {
            return beside_bin.to_string_lossy().to_string();
        }
    }

    // 2. Check ~/.cg-source/agents (installed via install.sh clone)
    let home = std::env::var("HOME").unwrap_or_default();
    let source_agents = format!("{home}/.cg-source/agents");
    if std::path::Path::new(&source_agents).exists() {
        return source_agents;
    }

    // 3. Check current directory (dev mode)
    if std::path::Path::new("agents").exists() {
        return "agents".to_string();
    }

    // 4. Fallback to source install location
    source_agents
}

fn kill_watch_process(project_root: &std::path::Path) -> bool {
    let pid_path = project_root.join(".gng").join("watch.pid");
    if let Ok(contents) = std::fs::read_to_string(&pid_path)
        && let Ok(pid) = contents.trim().parse::<u32>()
    {
        mcp::kill_mcp_pid(pid);
        let _ = std::fs::remove_file(&pid_path);
        return true;
    }
    false
}

async fn run_kill(path: PathBuf, all: bool) -> Result<()> {
    if all {
        // Kill MCP instances for all known projects
        let registry = project::ProjectRegistry::load().await.unwrap_or_default();
        let mut killed = 0usize;
        for entry in registry.list() {
            let project_root = &entry.path;
            if let Some(pid) = mcp::read_pid_file(project_root) {
                eprintln!("Killing MCP for '{}' (pid {})", entry.name, pid);
                mcp::kill_mcp_pid(pid);
                let _ = std::fs::remove_file(project_root.join(".gng").join("gng.pid"));
                killed += 1;
            }
            if kill_watch_process(project_root) {
                eprintln!("Killed gng watch for '{}'", entry.name);
                killed += 1;
            }
        }
        if killed == 0 {
            println!("No running MCP or watch instances found.");
        } else {
            println!("Killed {} instance(s).", killed);
        }
    } else {
        let canon = std::fs::canonicalize(&path).unwrap_or(path.clone());
        let mut killed = 0usize;
        if let Some(pid) = mcp::read_pid_file(&canon) {
            println!("Killing MCP server (pid {})", pid);
            mcp::kill_mcp_pid(pid);
            let _ = std::fs::remove_file(canon.join(".gng").join("gng.pid"));
            killed += 1;
        }
        if kill_watch_process(&canon) {
            println!("Killed gng watch process");
            killed += 1;
        }
        if killed == 0 {
            println!("No running MCP or watch processes found for {:?}", canon);
        }
    }
    Ok(())
}

fn run_plan_cmd(action: &PlanCommands) -> Result<()> {
    match action {
        PlanCommands::StateDump { human_stranded } => {
            let project_root = std::env::current_dir()?;
            let state_path = project_root.join(".gng").join("state.json");
            // Always regenerate from the current plan files so a stale
            // state.json (e.g. after archiving a plan) can't leak into the
            // statusline. This makes `gng plan state-dump` a true refresh.
            let _ = state_writer::write_state(&project_root);
            let data = std::fs::read_to_string(&state_path).unwrap_or_else(|_| {
                "{\"schema_version\":1,\"active_plans\":[],\"pending_notifications\":[]}"
                    .to_string()
            });
            if *human_stranded {
                // Only print if pending_notifications is non-empty.
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&data) {
                    let notifications = v
                        .get("pending_notifications")
                        .and_then(|n| n.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    if notifications > 0 {
                        println!("[gng] {} stranded dispatch notification(s):", notifications);
                        if let Some(arr) = v.get("pending_notifications").and_then(|n| n.as_array())
                        {
                            for note in arr {
                                println!("  {}", serde_json::to_string(note).unwrap_or_default());
                            }
                        }
                    }
                }
            } else {
                println!("{}", data);
            }
        }
    }
    Ok(())
}

fn run_checkpoint(action: &str, path: &std::path::Path) -> Result<()> {
    let project_root = if path == std::path::Path::new(".") {
        std::env::current_dir()?
    } else {
        path.to_path_buf()
    };
    let checkpoint_path = project_root.join(".gng").join("checkpoint.json");

    match action {
        "status" => {
            // Show token counts from checkpoint + git tags
            let tags = std::process::Command::new("git")
                .args(["tag", "--list", "checkpoint/*", "--sort=-version:refname"])
                .current_dir(&project_root)
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .unwrap_or_default();

            if checkpoint_path.exists() {
                let data =
                    std::fs::read_to_string(&checkpoint_path).unwrap_or_else(|_| "{}".to_string());
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&data) {
                    let tokens = v.get("tokens").and_then(|t| t.as_u64()).unwrap_or(0);
                    let calls = v.get("calls").and_then(|c| c.as_u64()).unwrap_or(0);
                    let ts = v
                        .get("timestamp")
                        .and_then(|t| t.as_str())
                        .unwrap_or("unknown");
                    println!(
                        "Last checkpoint: {} tokens, {} calls ({})",
                        tokens, calls, ts
                    );
                }
            } else {
                println!(
                    "No checkpoint saved yet. Run `gng checkpoint save` or use code_checkpoint(action=\"save\") in Claude."
                );
            }

            if !tags.trim().is_empty() {
                println!("\nCheckpoint history (git tags):");
                for tag in tags.lines().take(10) {
                    println!("  {}", tag);
                }
                println!("\nRestore any: git checkout <tag>");
            }
        }
        "list" => {
            let tags = std::process::Command::new("git")
                .args(["tag", "--list", "checkpoint/*", "--sort=-version:refname"])
                .current_dir(&project_root)
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .unwrap_or_default();

            if tags.trim().is_empty() {
                println!(
                    "No checkpoint tags found. Tags are created automatically when the session token limit is hit."
                );
            } else {
                for tag in tags.lines() {
                    println!("{}", tag);
                }
            }
        }
        "save" => {
            // Manual CLI save: write a checkpoint.json with current timestamp and a note
            if let Some(parent) = checkpoint_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let ts = chrono::Utc::now().to_rfc3339();
            let tag_name = format!("checkpoint/{}", chrono::Utc::now().format("%Y-%m-%dT%H-%M"));
            let data = serde_json::json!({
                "summary": "[Manual CLI checkpoint]",
                "tokens": 0,
                "calls": 0,
                "timestamp": ts,
            });
            std::fs::write(&checkpoint_path, serde_json::to_string_pretty(&data)?)?;

            // Also create a git tag
            let tagged = std::process::Command::new("git")
                .args(["tag", &tag_name])
                .current_dir(&project_root)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);

            println!("Checkpoint saved to .gng/checkpoint.json ({})", ts);
            if tagged {
                println!("Git tag created: {}", tag_name);
            }
        }
        "restore" => {
            if checkpoint_path.exists() {
                let data = std::fs::read_to_string(&checkpoint_path)?;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&data) {
                    let summary = v
                        .get("summary")
                        .and_then(|s| s.as_str())
                        .unwrap_or("(empty)");
                    let ts = v
                        .get("timestamp")
                        .and_then(|t| t.as_str())
                        .unwrap_or("unknown");
                    println!("Checkpoint from {}:\n\n{}", ts, summary);
                } else {
                    println!("{}", data);
                }
            } else {
                println!("No checkpoint found at {}", checkpoint_path.display());
            }
        }
        _ => {
            eprintln!(
                "Unknown action '{}'. Use: save | restore | status | list",
                action
            );
            std::process::exit(1);
        }
    }
    Ok(())
}

/// Run biography synthesis for all levels in dependency order.
///
/// - `force_all`: when `true`, re-synthesize every entity ignoring stored hashes.
/// - `level_str`: which level(s) to run — see `SynthesisLevels::parse`.
async fn run_synthesize(path: PathBuf, force_all: bool, level_str: String) -> Result<()> {
    use crate::synthesize::SynthesisContext;

    let project_root = if path == std::path::Path::new(".") {
        std::env::current_dir()?
    } else {
        path.clone()
    };

    // Bootstrap the store + text/embedding providers + level in one place.
    // `init` parses the level strictly, so a bad --level is a hard error here
    // (before any synthesis) rather than a silent fall back to all levels.
    let ctx = SynthesisContext::init(&project_root, &level_str)?;

    let mode = if force_all { "--all" } else { "--dirty" };
    // Print the resolved level selection, not the raw input.
    println!(
        "Synthesizing biographies: level={} mode={}",
        ctx.levels, mode
    );

    let report = ctx.run(force_all).await?;
    println!("{}", report);

    // Clear the bio_dirty.txt marker so the watcher doesn't accumulate stale
    // entries from before this synthesis run.
    let dirty_path = project_root.join(".gng").join("bio_dirty.txt");
    let _ = std::fs::remove_file(&dirty_path);

    Ok(())
}

/// Simple pseudo-random for simulation (not cryptographically secure)
fn rand_simple() -> f32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    (nanos % 1000) as f32 / 1000.0
}

#[cfg(test)]
mod gg_cli_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn startup_index_deadline_defaults_under_client_timeout() {
        // Unset -> a default that leaves headroom under Claude Code's 30s connect
        // timeout, so a cold index can never present as "failed to connect".
        let d = parse_startup_index_deadline(None).expect("default must be bounded");
        assert!(d.as_secs() > 0 && d.as_secs() < 30, "got {d:?}");
        // 0 opts back into blocking until the graph is fully built.
        assert_eq!(parse_startup_index_deadline(Some("0")), None);
        assert_eq!(
            parse_startup_index_deadline(Some("5")),
            Some(std::time::Duration::from_secs(5))
        );
        // Garbage falls back to the default rather than blocking forever.
        assert_eq!(
            parse_startup_index_deadline(Some("later")),
            parse_startup_index_deadline(None)
        );
    }

    #[test]
    fn mcp_entry_is_worktree_portable() {
        let entry = ganglia_mcp_entry();
        // PATH-resolved, so the file isn't tied to one machine's install prefix.
        assert_eq!(entry["command"], "gng");
        // CWD-relative, so the same committed .mcp.json is correct in every git
        // worktree. An absolute path here would point sibling worktrees at the
        // wrong graph.
        assert_eq!(entry["args"], serde_json::json!(["mcp", "."]));
        let rendered = entry.to_string();
        assert!(
            !rendered.contains('/'),
            "no filesystem path may leak into the entry: {rendered}"
        );
    }

    #[test]
    fn mcp_json_ganglia_detection() {
        assert!(mcp_json_registers_ganglia(
            r#"{"mcpServers":{"ganglia":{"command":"gng"}}}"#
        ));
        assert!(!mcp_json_registers_ganglia(r#"{"mcpServers":{}}"#));
        assert!(!mcp_json_registers_ganglia(""));
    }

    #[test]
    fn gg_save_parses_include_and_exclude_flags() {
        let args = Args::try_parse_from([
            "gng",
            "gg",
            "save",
            "--include-file",
            "src/auth.rs",
            "--exclude-symbol",
            "validate_email",
            "--intent",
            "JWT refresh",
            "--notes",
            "design notes here",
        ])
        .expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd:
                    GgCmd::Save {
                        include_file,
                        exclude_symbol,
                        intent,
                        notes,
                        ..
                    },
            }) => {
                assert_eq!(include_file, vec!["src/auth.rs".to_string()]);
                assert_eq!(exclude_symbol, vec!["validate_email".to_string()]);
                assert_eq!(intent.as_deref(), Some("JWT refresh"));
                assert_eq!(notes.as_deref(), Some("design notes here"));
            }
            other => panic!("expected gg save, got {other:?}"),
        }
    }

    #[test]
    fn gg_show_parses_name() {
        let args =
            Args::try_parse_from(["gng", "gg", "show", "auth"]).expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd: GgCmd::Show { name },
            }) => assert_eq!(name, "auth"),
            other => panic!("expected gg show, got {other:?}"),
        }
    }

    #[test]
    fn gg_book_parses_name_only() {
        let args =
            Args::try_parse_from(["gng", "gg", "book", "auth"]).expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd:
                    GgCmd::Book {
                        name,
                        export,
                        no_pager,
                    },
            }) => {
                assert_eq!(name, "auth");
                assert_eq!(export, None);
                assert!(!no_pager);
            }
            other => panic!("expected gg book, got {other:?}"),
        }
    }

    #[test]
    fn gg_book_parses_name_and_export() {
        let args =
            Args::try_parse_from(["gng", "gg", "book", "auth", "--export", "/tmp/auth-book.md"])
                .expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd:
                    GgCmd::Book {
                        name,
                        export,
                        no_pager,
                    },
            }) => {
                assert_eq!(name, "auth");
                assert_eq!(export, Some(std::path::PathBuf::from("/tmp/auth-book.md")));
                assert!(!no_pager);
            }
            other => panic!("expected gg book, got {other:?}"),
        }
    }

    #[test]
    fn gg_book_parses_no_pager_flag() {
        let args = Args::try_parse_from(["gng", "gg", "book", "auth", "--no-pager"])
            .expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd:
                    GgCmd::Book {
                        name,
                        export,
                        no_pager,
                    },
            }) => {
                assert_eq!(name, "auth");
                assert_eq!(export, None);
                assert!(no_pager);
            }
            other => panic!("expected gg book, got {other:?}"),
        }
    }

    #[test]
    fn export_book_to_path_writes_notes_verbatim_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth-book.md");
        let notes = "# auth\n\nWhy: capture reasoning the diff can't show.\n\n## Chapters\n\n### 2026-07-02T10:00:00Z \u{00b7} abc1234\nChose sidecar journal over inline markers.\n";

        export_book_to_path(&path, notes).expect("export should succeed");

        let contents = std::fs::read_to_string(&path).expect("exported file should be readable");
        assert_eq!(contents, notes);

        let book = ganglion::book::parse(&contents);
        assert_eq!(book.chapters.len(), 1);
        assert_eq!(book.preface, "Why: capture reasoning the diff can't show.");
    }

    #[test]
    fn export_book_to_path_errors_on_unwritable_path() {
        let err = export_book_to_path(
            std::path::Path::new("/nonexistent-dir-for-gg-book-test/out.md"),
            "notes",
        )
        .expect_err("writing under a nonexistent directory should error");
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn gg_chapter_parses() {
        let args = Args::try_parse_from(["gng", "gg", "chapter", "chose X", "--tag", "gate"])
            .expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd: GgCmd::Chapter { text, tag, sub },
            }) => {
                assert_eq!(text, "chose X");
                assert_eq!(tag, vec!["gate".to_string()]);
                assert_eq!(sub, None);
            }
            other => panic!("expected gg chapter, got {other:?}"),
        }
    }

    #[test]
    fn gg_chapter_parses_sub_flag() {
        let args = Args::try_parse_from(["gng", "gg", "chapter", "chose X", "--sub", "auth-flow"])
            .expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd: GgCmd::Chapter { text, tag, sub },
            }) => {
                assert_eq!(text, "chose X");
                assert!(tag.is_empty());
                assert_eq!(sub, Some("auth-flow".to_string()));
            }
            other => panic!("expected gg chapter, got {other:?}"),
        }
    }

    #[test]
    fn gg_chapter_rejects_reserved_sub_sentinel() {
        let err = Args::try_parse_from(["gng", "gg", "chapter", "chose X", "--sub", "(none)"])
            .expect_err("\"(none)\" must be rejected as a reserved sub-feature name");
        assert!(err.to_string().contains("reserved"));
    }

    #[test]
    fn gg_watch_install_parses() {
        let args = Args::try_parse_from(["gng", "gg", "watch", "install", "--scope", "user"])
            .expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd:
                    GgCmd::Watch {
                        cmd: GgWatchCmd::Install { scope },
                    },
            }) => {
                assert_eq!(scope, "user");
            }
            other => panic!("expected gg watch install, got {other:?}"),
        }
    }

    #[test]
    fn gg_strip_markers_defaults_to_dry_run() {
        let args = Args::try_parse_from(["gng", "gg", "strip-markers"])
            .expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd: GgCmd::StripMarkers { range, apply },
            }) => {
                assert_eq!(range, None);
                assert!(!apply, "strip-markers must default to dry-run (no --apply)");
            }
            other => panic!("expected gg strip-markers, got {other:?}"),
        }
    }

    #[test]
    fn gg_strip_markers_parses_range_and_apply() {
        let args = Args::try_parse_from([
            "gng",
            "gg",
            "strip-markers",
            "--range",
            "abc123..def456",
            "--apply",
        ])
        .expect("clap parse should succeed");
        match args.command {
            Some(Commands::Gg {
                cmd: GgCmd::StripMarkers { range, apply },
            }) => {
                assert_eq!(range, Some("abc123..def456".to_string()));
                assert!(apply);
            }
            other => panic!("expected gg strip-markers, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod handshake_replay_tests {
    use super::{Handshake, REPLAY_ID, is_replay_response};

    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","clientInfo":{"name":"claude-code"}}}"#;
    const DONE: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

    #[test]
    fn only_handshake_frames_are_remembered() {
        let mut hs = Handshake::default();
        hs.observe(r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{}}"#);
        hs.observe("not json at all");
        assert!(
            hs.replay_frames(REPLAY_ID).is_empty(),
            "nothing to replay yet"
        );

        hs.observe(INIT);
        hs.observe(DONE);
        assert_eq!(hs.replay_frames(REPLAY_ID).len(), 2);
    }

    #[test]
    fn replayed_initialize_keeps_its_params_but_gets_a_sentinel_id() {
        let mut hs = Handshake::default();
        hs.observe(INIT);
        hs.observe(DONE);
        let frames = hs.replay_frames(REPLAY_ID);

        let init: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(init["method"], "initialize");
        assert_eq!(
            init["params"]["clientInfo"]["name"], "claude-code",
            "a fresh daemon must see the same handshake the client sent"
        );
        assert_eq!(
            init["id"], REPLAY_ID,
            "the id must differ from the client's, or the client gets a second \
             response for an id it already resolved"
        );
        assert_eq!(frames[1], DONE, "initialized must follow initialize");
    }

    #[test]
    fn a_replay_response_is_recognised_and_a_real_one_is_not() {
        assert!(is_replay_response(&format!(
            r#"{{"jsonrpc":"2.0","id":"{REPLAY_ID}","result":{{}}}}"#
        )));
        assert!(!is_replay_response(
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#
        ));
        assert!(!is_replay_response(
            r#"{"jsonrpc":"2.0","method":"notifications/message"}"#
        ));
    }

    #[test]
    fn initialized_alone_is_not_worth_replaying() {
        // Without the initialize itself, replaying the notification would put a
        // fresh daemon into a state the client never asked for.
        let mut hs = Handshake::default();
        hs.observe(DONE);
        assert!(hs.replay_frames(REPLAY_ID).is_empty());
    }
}

#[cfg(test)]
mod stall_action_tests {
    use super::{StallAction, stall_action};
    use std::time::Duration;

    const LONG: Duration = Duration::from_secs(3600);

    #[test]
    fn silence_with_nothing_outstanding_is_not_a_problem() {
        // An idle session is quiet by definition. Probing it would restart
        // healthy daemons for no reason.
        assert_eq!(stall_action(false, LONG, None), StallAction::Wait);
        assert_eq!(stall_action(false, LONG, Some(LONG)), StallAction::Wait);
    }

    #[test]
    fn a_daemon_that_has_gone_quiet_gets_probed() {
        assert_eq!(
            stall_action(true, Duration::from_secs(1), None),
            StallAction::Wait
        );
        assert_eq!(stall_action(true, LONG, None), StallAction::Probe);
    }

    #[test]
    fn an_unanswered_probe_is_only_overdue_not_a_verdict() {
        // An overdue probe sends the bridge to the daemon's health file
        // (daemon::judge_liveness); it never condemns the daemon by itself — a
        // loaded box can delay a healthy daemon's answer by many seconds.
        assert_eq!(
            stall_action(true, LONG, Some(Duration::from_millis(1))),
            StallAction::Wait
        );
        assert_eq!(
            stall_action(true, LONG, Some(LONG)),
            StallAction::ProbeOverdue
        );
    }

    #[test]
    fn a_long_running_call_is_not_mistaken_for_a_wedge() {
        // The whole risk of this watchdog: killing a daemon mid-build. As long
        // as the probe comes back, quiet is fine however long it lasts.
        assert_eq!(stall_action(true, LONG, None), StallAction::Probe);
        // ...probe answered, so the caller clears it, and we are back to Wait.
        assert_eq!(stall_action(true, LONG, None), StallAction::Probe);
    }
}

#[cfg(all(test, unix))]
mod replace_wedged_daemon_tests {
    use super::{daemon, replace_wedged_daemon};

    struct Sleeper(std::process::Child);
    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn sleeper() -> Sleeper {
        Sleeper(
            std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("spawn sleep"),
        )
    }

    fn exited(child: &mut std::process::Child) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if child.try_wait().ok().flatten().is_some() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn only_the_daemon_we_judged_is_killed_and_only_by_one_bridge() {
        let project =
            std::path::PathBuf::from(format!("/gng-test/replace-wedged/{}", std::process::id()));
        let pid_file = daemon::socket_path(&project).with_extension("pid");
        std::fs::create_dir_all(pid_file.parent().unwrap()).unwrap();

        let mut current = sleeper(); // the daemon now owning the socket
        let judged = sleeper(); // the one an old connection was talking to
        std::fs::write(&pid_file, current.0.id().to_string()).unwrap();

        // A replacement is already up: the bridge that judged the old daemon
        // must not take the new one down (the restart storm).
        assert!(!replace_wedged_daemon(&project, Some(judged.0.id())));
        assert!(
            current.0.try_wait().unwrap().is_none(),
            "replacement was killed"
        );

        // Another bridge is mid-restart: leave it to them.
        let held = daemon::try_acquire_lock(&daemon::restart_lock_path(&project))
            .unwrap()
            .expect("restart lock");
        assert!(!replace_wedged_daemon(&project, Some(current.0.id())));
        assert!(current.0.try_wait().unwrap().is_none());
        drop(held);

        // No pid to go on: never guess.
        assert!(!replace_wedged_daemon(&project, None));

        // The genuine case: our daemon, lock free.
        assert!(replace_wedged_daemon(&project, Some(current.0.id())));
        assert!(exited(&mut current.0), "the judged daemon should be gone");

        let _ = std::fs::remove_file(&pid_file);
        let _ = std::fs::remove_file(daemon::restart_lock_path(&project));
    }
}

#[cfg(test)]
mod restart_budget_tests {
    use super::{MAX_RESTARTS, STABLE_CONNECTION, restart_budget};
    use std::time::Duration;

    #[test]
    fn back_to_back_failures_accumulate() {
        // Something is genuinely broken: each attempt dies immediately.
        let quick = Duration::from_millis(50);
        let mut spent = 0;
        for expected in 1..=5 {
            spent = restart_budget(spent, quick);
            assert_eq!(spent, expected);
        }
    }

    #[test]
    fn a_connection_that_lasted_is_not_a_strike() {
        // An upgrade, an OOM, an ordinary crash hours in. A long session will
        // see several of these and must not be spent out of existence by them.
        assert_eq!(restart_budget(19, STABLE_CONNECTION), 0);
        assert_eq!(restart_budget(19, Duration::from_secs(3600)), 0);
    }

    #[test]
    fn a_healthy_session_never_exhausts_the_budget() {
        // One daemon restart every half hour, for a working day.
        let mut spent = 0;
        for _ in 0..16 {
            spent = restart_budget(spent, Duration::from_secs(1800));
            assert!(spent <= MAX_RESTARTS, "a healthy session was given up on");
        }
        assert_eq!(spent, 0);
    }

    #[test]
    fn a_failure_just_short_of_stable_still_counts() {
        let almost = STABLE_CONNECTION - Duration::from_millis(1);
        assert_eq!(restart_budget(3, almost), 4);
    }
}
