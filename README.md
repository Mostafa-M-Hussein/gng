# Ganglia

> **Code graph MCP server for Claude Code, Cursor & Codex.** Gives your AI coding agent impact analysis, cross-session memory, and a real-time call graph of your codebase — fewer tokens, 100% local.

[ganglia.dev](https://ganglia.dev) · [Compare](https://ganglia.dev/compare) · [Docs](https://ganglia.dev/docs) · [Tools](https://ganglia.dev/tools) · [Changelog](https://ganglia.dev/changelog)

---

AI coding agents lose the thread on large codebases — they re-read files every turn, miss which callers a change breaks, and forget what you decided last session. **Ganglia** is a code-context MCP server that fixes all three: it builds a real-time graph of your project — every function, class, type, import and call edge — and exposes it over the Model Context Protocol so the agent asks precise structural questions instead of grepping.

What sets it apart from other code-graph and RAG MCP servers:

- **Impact analysis you can trust** — `code_impact` returns the blast radius of a change with a **confidence score** (decays by call distance and edge type), so the agent knows what actually breaks before it edits.
- **Cross-session memory** — decisions, gotchas and context persist across sessions and are tied to the graph, not a scratchpad the agent forgets.
- **Multi-agent coordination** — run a **squad** of agents in parallel git worktrees with a semantic-conflict gate that catches merges git reports as clean but that break the build.

And yes, it's cheap on tokens: a multi-step query that costs ~10K tokens of file reads comes back in ~1.5K tokens of graph answers. **[Code Mode](https://ganglia.dev/docs/code-mode)** (`gng_run`) collapses the rest — chain tool calls in sandboxed JS server-side, and the LLM only sees the final result.

## Install

One command wires Ganglia into your AI agent — no account, no upload, zero config:

```bash
npx @ganglia/cli@latest install --global
```

Or install the `gng` binary globally:

```bash
npm install -g @ganglia/cli && gng install --global
```

```bash
# One-line installer
curl -fsSL https://ganglia.dev/install.sh | sh
```

Claude Code, Cursor, Codex and Windsurf pick up the MCP server automatically after install.

## Use

```bash
cd /your/project
gng init .                # local-first, zero setup
gng install --global      # wire into your AI agent
```

That's it. Open your agent, ask it about your codebase — it routes through the graph tools instead of reading files.

For live updates while you code:

```bash
gng watch .
```

## How Ganglia compares

Most code-context MCP servers stop at "map the repo." Ganglia adds the layer above it — memory and coordination — that the others don't have:

| | Ganglia | CodeGraph | Serena | Claude Context |
|---|---|---|---|---|
| Mechanism | call graph + semantic | tree-sitter → SQLite | LSP symbols | vector RAG |
| Confidence-scored impact | ✓ | keyword | refs only | ✕ |
| Cross-session memory | ✓ | ✕ | ✕ | ✕ |
| Multi-agent coordination | ✓ | ✕ | ✕ | ✕ |
| Portable features (Ganglion) | ✓ | ✕ | ✕ | ✕ |
| Runs 100% local | ✓ | ✓ | ✓ | needs vector DB |

Full, honest breakdown — including where the others win: **[ganglia.dev/compare](https://ganglia.dev/compare)**.

## What's in the box

- **Graph queries** — `code_callers`, `code_callees`, `code_trace`, `code_related`, `code_imports`, `code_structure`, `code_summary`
- **Impact & refactoring** — `code_impact` (confidence-scored blast radius), `code_rename_symbol` (word-boundary safe across files)
- **Search** — `code_grep`, `code_search`, `code_quick`, `code_semantic_search` (finds code by meaning, not keywords)
- **Routing & types** — `code_route`, `code_route_trace`, `code_type`, `code_type_usages`, `code_schema`
- **Memory** — `code_memory` (cross-session, local-first by default; cloud sync opt-in)
- **Knowledge** — `code_knowledge` (graph-backed notes linked to code via ABOUT edges)
- **Build / test / lint** — `code_build`, `code_test`, `code_lint`, `code_exec` with errors mapped to graph functions
- **Code Mode** — `gng_run` runs sandboxed JS that calls every other tool via `gng.*` wrappers; intermediate results stay server-side
- **Prompt components** — `code_prompt_components`, `code_prompt_component`, `code_prompt_pipeline`: prompt templates that auto-fill from the graph and chain into presets

Full reference: [ganglia.dev/tools](https://ganglia.dev/tools)

## Languages

Python, JavaScript, TypeScript, Rust, Go, Java, C, C++, C#, PHP, Ruby, Swift, Scala — 20+ languages via tree-sitter, plus Bash, Lua, Dart, Elixir, Haskell, Julia and Zig. Incremental parser, sub-5ms per file.

## Local-first

The default backend is a single embedded file under `.gng/` per project. Zero external dependencies — works offline, works in CI, works in air-gapped environments. Cross-session memory falls back to a local store with semantic recall on your machine. No account required for any of this.

A shared backend with a live web dashboard is available for teams — opt in via `gng init . --backend shared`.

## Squad — a team of AI agents

Run several agents as a team, each in its own git worktree with the `code_*` graph tools wired in, coordinated by a **semantic-conflict gate** so parallel work doesn't silently break the build. Drive them from the terminal with **`gng squad tui`** (a lazygit-style dashboard: live roster, group chat, per-agent streaming log + diff, `/` command palette), or from the native **Ganglia Desktop** app (group chat, live streaming, Safe-mode approvals, and a remote workspace that runs a squad on an SSH host).

## Commands

```bash
gng init <path>         # initialize project + write CLAUDE.md
gng watch <path>        # live graph updates as you code
gng mcp -p <path>       # start MCP server (used by Claude Code/Cursor)
gng install [--global]  # wire MCP server into your agent's config
gng stats -p <path>     # graph size, last index time
gng squad add "<task>"  # add an AI agent (its own worktree + gng MCP)
gng squad tui           # terminal dashboard: roster · chat · live log · diff
gng login               # activate Pro features (cloud memory, dashboard)
```

`gng --help` lists everything.

## Pricing

- **Free** — every graph tool, local memory, semantic search, Code Mode, impact analysis. No account required.
- **Pro** — cross-machine memory sync, live web dashboard, and team squad coordination. [ganglia.dev/pricing](https://ganglia.dev/pricing)

## License

Apache-2.0. See [LICENSE](LICENSE). Hosted Pro features are a separate paid service.
