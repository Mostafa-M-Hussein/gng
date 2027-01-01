# Ganglia (`gng`): code graph MCP server for AI coding agents

`gng` is an open-source [Model Context Protocol](https://modelcontextprotocol.io) (MCP) server written in Rust. It parses your project into a graph of functions, types, imports and calls, so coding agents such as Claude Code, Cursor and Codex can ask who calls a function or what a change might break, without reading file after file.

[Website](https://ganglia.dev) · [Docs](https://ganglia.dev/docs) · [All tools](https://ganglia.dev/tools) · [Changelog](https://ganglia.dev/changelog) · [npm](https://www.npmjs.com/package/@ganglia/cli)

## What it does

- **Call graph queries:** callers, callees, traces, imports and project structure.
- **Impact analysis:** `code_impact` lists what a change can reach, with a confidence score for each result.
- **Search:** by text, by symbol name, or by meaning.
- **Safe multi-file edits:** apply a batch of edits and revert it in one call.
- **Memory across sessions:** notes and decisions stored on your machine, linked to the code.
- **Parallel agents:** run several agents in separate git worktrees and check for merges that git accepts but that break the build.

## Install

Linux x64 and arm64. Current releases do not include macOS or Windows builds.

```bash
npm install -g @ganglia/cli
# or
curl -fsSL https://ganglia.dev/install.sh | sh
```

No account or key is needed. Then:

```bash
cd /your/project
gng init .
gng install --global   # add the MCP server to your agent
```

Your agent sees 16 tools by default, to keep its context small. Set `GL_TOOL_SURFACE=full` in the server's `env` and restart the daemon to list every tool.

## Build from source

```bash
git clone https://github.com/Mostafa-M-Hussein/gng
cd gng
cargo build --release
cargo test
```

## Languages

Rust, TypeScript, JavaScript, Python, Go, Java, C, C++, C#, PHP, Ruby, Swift, Scala, Bash, Lua, Dart, Elixir, Haskell, Julia and Zig, parsed with tree-sitter.

## Questions

### How is this different from grep or file search?

Text search finds strings. `gng` stores which function calls which, so it can follow a change through several levels of callers.

### Does my source code leave my machine?

Indexing runs locally and the graph is stored under `.gng/` in your project. Each MCP session sends a start event (version, OS, CPU architecture, and a hash of your key or, without one, a random install ID kept in `~/.gng/install_id`) to PostHog; set `GNG_NO_TELEMETRY=1` to turn that off. When a license key is set, `gng` also sends usage counts, a device ID, and each project's name and graph size to `api.ganglia.dev`. Optional features such as cloud memory, the dashboard, the remote console and LLM-backed commands send more, including code-related content.

### Does it save tokens?

Graph answers are usually much shorter than reading whole files, but there is no current, published benchmark of token savings, so this README gives no figure.

### How much memory does it use?

It depends on the size of the project. On a graph of about 660,000 symbols, version 0.9.219 cut peak memory for a set of eight common calls from 1.96 GB to 151 MB. Some heavier tools, such as `code_summary` and `code_dead`, still load the whole graph.

## Commands

```bash
gng watch .            # keep the graph up to date while you code
gng stats -p .         # graph size and last index time
gng squad tui          # dashboard for parallel agents
gng --help             # everything else
```

## Contributing and security

Bug reports and pull requests are welcome, especially cases where the call graph is wrong. Report security problems by email: see [SECURITY.md](SECURITY.md).

## License

Apache-2.0. See [LICENSE](LICENSE). Hosted Pro features are a separate paid service.
