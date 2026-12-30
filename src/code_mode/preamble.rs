//! Generate the JS preamble injected into every sandbox run.
//!
//! The preamble defines `gng.code.*`, `gng.knowledge.*`, etc. wrappers that
//! call back into Rust via `__gng_call`. Generated from a static tool registry
//! so JS namespaces stay in sync with what the MCP server actually exposes.

/// One entry in the tool registry: maps a JS path like `gng.code.grep` to the
/// underlying MCP tool name like `code_grep`.
pub struct ToolBinding {
    /// Namespace: "code", "knowledge", "memory", "deliberation", "doc"
    pub namespace: &'static str,
    /// Method name under the namespace (no "code_" prefix)
    pub method: &'static str,
    /// Full MCP tool name to dispatch to
    pub mcp_name: &'static str,
}

/// All bindings exposed under `gng.*` in the sandbox.
pub const TOOL_BINDINGS: &[ToolBinding] = &[
    // ── gng.code.* — navigation / search
    b("code", "overview", "code_overview"),
    b("code", "structure", "code_structure"),
    b("code", "signature", "code_signature"),
    b("code", "get", "code_get"),
    b("code", "context", "code_context"),
    b("code", "search", "code_search"),
    b("code", "callers", "code_callers"),
    b("code", "callees", "code_callees"),
    b("code", "error_context", "code_error_context"),
    b("code", "grep", "code_grep"),
    b("code", "files", "code_files"),
    b("code", "projects", "code_projects"),
    b("code", "switch_project", "code_switch_project"),
    b("code", "quick", "code_quick"),
    b("code", "related", "code_related"),
    b("code", "map", "code_map"),
    b("code", "hotspots", "code_hotspots"),
    b("code", "summary", "code_summary"),
    b("code", "toc", "code_toc"),
    b("code", "diff_context", "code_diff_context"),
    b("code", "trace", "code_trace"),
    b("code", "imports", "code_imports"),
    b("code", "type", "code_type"),
    b("code", "dead", "code_dead"),
    b("code", "test_for", "code_test_for"),
    b("code", "changelog", "code_changelog"),
    b("code", "annotate", "code_annotate"),
    // ── RAG: semantic search over the graph
    b("code", "embed_index", "code_embed_index"),
    b("code", "semantic_search", "code_semantic_search"),
    b("code", "similar", "code_similar"),
    b("code", "schema", "code_schema"),
    b("code", "route", "code_route"),
    b("code", "env", "code_env"),
    b("code", "rename_symbol", "code_rename_symbol"),
    b("code", "impact", "code_impact"),
    b("code", "route_trace", "code_route_trace"),
    b("code", "type_usages", "code_type_usages"),
    b("code", "build", "code_build"),
    b("code", "test", "code_test"),
    b("code", "lint", "code_lint"),
    b("code", "exec", "code_exec"),
    b("code", "knowledge", "code_knowledge"),
    b("code", "patterns", "code_patterns"),
    b("code", "rules", "code_rules"),
    b("code", "memory", "code_memory"),
    b("code", "config", "code_config"),
    b("code", "deadgame", "code_deadgame"),
    b("code", "agenda", "code_agenda"),
    b("code", "checkpoint", "code_checkpoint"),
    // ── gng.smart.* — cloud comprehension layer
    b("smart", "read", "code_smart_read"),
    b("smart", "grep", "code_smart_grep"),
    b("smart", "diff", "code_smart_diff"),
    b("smart", "context", "code_smart_context"),
    // ── gng.doc.* — external document graph
    b("doc", "index", "doc_index"),
    b("doc", "list", "doc_list"),
    b("doc", "toc", "doc_toc"),
    b("doc", "get", "doc_get"),
    b("doc", "query", "doc_query"),
    // ── gng.deliberation.*
    b("deliberation", "start", "deliberation_start"),
    b("deliberation", "opinion", "deliberation_opinion"),
    b("deliberation", "status", "deliberation_status"),
    b("deliberation", "result", "deliberation_result"),
    b("conductor", "ci", "conductor_ci"),
    b("conductor", "suggest", "conductor_suggest"),
    b("conductor", "plan", "conductor_plan"),
    b("squad", "status", "squad_status"),
    b("squad", "conflicts", "squad_conflicts"),
    b("code", "query", "code_query"),
    b("session", "remember", "remember"),
];

const fn b(ns: &'static str, method: &'static str, mcp: &'static str) -> ToolBinding {
    ToolBinding {
        namespace: ns,
        method,
        mcp_name: mcp,
    }
}

/// Generate the JS preamble as a single string.
///
/// Output looks like:
/// ```js
/// const __call = (t, a) => JSON.parse(__gng_call(t, JSON.stringify(a ?? {})));
/// const gng = {
///   code: {
///     grep: (a) => __call('code_grep', a),
///     ...
///   },
///   ...
/// };
/// ```
pub fn generate() -> String {
    // Group bindings by namespace
    let mut namespaces: std::collections::BTreeMap<&str, Vec<&ToolBinding>> = Default::default();
    for b in TOOL_BINDINGS {
        namespaces.entry(b.namespace).or_default().push(b);
    }

    let mut out = String::with_capacity(8192);
    out.push_str("const __call = (t, a) => JSON.parse(__gng_call(t, JSON.stringify(a ?? {})));\n");
    // Proxy wrapper: typing `gng.code.rgep({...})` should throw a useful error
    // naming the available methods instead of "not a function".
    out.push_str(
        "const __guard = (ns, obj) => new Proxy(obj, { get(t, p) { \
            if (typeof p !== 'string' || p in t) return t[p]; \
            if (p === 'then' || p === 'toJSON') return undefined; \
            return () => { throw new Error('Unknown method gng.' + ns + '.' + p + ' — available: ' + Object.keys(t).sort().join(', ')); }; \
        }});\n",
    );
    out.push_str("const gng = {\n");

    for (ns, bindings) in &namespaces {
        out.push_str(&format!("  {}: __guard('{}', {{\n", ns, ns));
        for b in bindings {
            out.push_str(&format!(
                "    {}: (args) => __call('{}', args),\n",
                b.method, b.mcp_name
            ));
        }
        out.push_str("  }),\n");
    }

    out.push_str("};\n");
    // Also expose a plain `call` for tools not in the static list
    out.push_str("gng.call = (name, args) => __call(name, args);\n");
    // gng.search(query) — list callable (read-only) method paths matching a
    // substring, so the model can discover the API without all schemas loaded.
    out.push_str("gng.search = (q) => {\n");
    out.push_str("  const all = [\n");
    for binding in TOOL_BINDINGS {
        if !crate::tool_policy::is_read_only(binding.mcp_name) {
            continue;
        }
        out.push_str(&format!(
            "    'gng.{}.{}',\n",
            binding.namespace, binding.method
        ));
    }
    out.push_str("  ];\n");
    out.push_str("  const query = (q || '').toLowerCase();\n");
    out.push_str("  return all.filter((p) => p.toLowerCase().includes(query));\n");
    out.push_str("};\n");

    out
}

/// Self-contained description for the `gng_run` MCP tool. Lists every wrapper
/// inline so clients can write valid code without a separate resource fetch.
pub fn tool_description() -> String {
    let mut s = String::with_capacity(1800);
    s.push_str(
        "Code Mode — run a sandboxed JavaScript snippet that chains multiple Ganglia tools server-side. \
         ONE gng_run call replaces N individual tool calls: intermediate results never enter your context, \
         so multi-step workflows use 5-10× fewer tokens than the equivalent sequence. \
         PREFER gng_run whenever you'd make 3+ sequential tool calls.\n\n\
         ## How it works\n\
         Write JS. Call `gng.<namespace>.<method>(args)` — returns are synchronous (no await). \
         Use `return` to yield the final value (any JSON-serializable type). \
         Sandboxed: no fs, no fetch, no process. 256MB / 30s limits.\n\n\
         ## Return values\n\
         Tools that return structured data (e.g. code_overview, code_callers, code_schema) return \
         parsed JSON objects/arrays — field access works: `gng.code.overview().nodes`. \
         Tools that return prose output (e.g. code_grep, code_summary, code_get, code_test_for, \
         code_dead) return a formatted string — use the result as text, do not attempt field access.\n\n\
         ## Example\n\
         ```js\n\
         // Collect caller counts for the three most-called functions\n\
         const hot = gng.code.hotspots({ type: 'called', limit: 3 });\n\
         return hot;\n\
         ```\n\n\
         ## Available wrappers\n",
    );

    // Group by namespace and emit a compact list
    let mut namespaces: std::collections::BTreeMap<&str, Vec<&ToolBinding>> = Default::default();
    for b in TOOL_BINDINGS {
        namespaces.entry(b.namespace).or_default().push(b);
    }
    for (ns, bindings) in &namespaces {
        s.push_str(&format!("**gng.{}** — ", ns));
        let names: Vec<&str> = bindings.iter().map(|b| b.method).collect();
        s.push_str(&names.join(", "));
        s.push('\n');
    }
    s.push_str(
        "\nAlso: `gng.search('grep')` — find read methods by keyword; `gng.call(name, args)` — escape hatch for any registered READ tool by full name. Code-mode is READ-ONLY: tools that edit files, run shell, or write memory/graph/config are separate native tools that prompt the user — they cannot be called here.\n\n\
         ## Common patterns\n\
         - Impact before change: `gng.code.impact({name, depth: 3})`\n\
         - Semantic → graph: `gng.code.semantic_search({query}).flatMap(h => gng.code.callers({name: h.name}))`\n\
         - Route trace: `gng.code.route_trace({route, method})`\n\
         - Build + fix: `gng.code.build()` returns errors mapped to functions\n\
         \n\
         Full typed API (optional): MCP resource `ganglia://types/api.d.ts`.",
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preamble_defines_gng_search_over_read_methods() {
        let p = generate();
        assert!(p.contains("gng.search ="), "search helper must be defined");
        assert!(
            p.contains("'gng.code.grep'"),
            "a read method is in the search index"
        );
        assert!(
            !p.contains("'gng.code.rename_symbol'"),
            "mutating methods must be excluded from the search index"
        );
        assert!(
            p.contains("'gng.conductor.ci'"),
            "conductor tools must be exposed as gng.* wrappers in code-mode"
        );
        assert!(
            p.contains("'gng.code.query'"),
            "read-only code_query must be exposed as a gng.* wrapper in code-mode"
        );
    }

    #[test]
    fn tool_description_contains_everything() {
        let d = tool_description();
        assert!(
            d.contains("gng.search"),
            "gng.search must be documented in the tool description"
        );
        assert!(d.contains("gng.code"));
        assert!(d.contains("gng.doc"));
        assert!(d.contains("gng.deliberation"));
        assert!(d.contains("grep"));
        assert!(d.contains("semantic_search"));
        assert!(d.contains("gng.call"));
        // Sanity check: should be compact — under 4K chars
        assert!(d.len() < 4000, "tool_description too large: {}", d.len());
    }

    #[test]
    fn preamble_non_empty() {
        let p = generate();
        assert!(p.contains("const gng ="));
        assert!(p.contains("code:"));
        assert!(p.contains("grep:"));
        assert!(p.contains("code_grep"));
    }

    #[test]
    fn preamble_has_all_namespaces() {
        let p = generate();
        for ns in &["code:", "doc:", "deliberation:", "smart:"] {
            assert!(p.contains(ns), "missing namespace: {}", ns);
        }
    }

    #[test]
    fn preamble_includes_call_escape_hatch() {
        let p = generate();
        assert!(p.contains("gng.call ="));
    }
}
