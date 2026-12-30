//! Generate TypeScript .d.ts — given to the LLM so it can write typed code.
//!
//! Emitted as an MCP resource at `ganglia://types/api.d.ts`. The LLM fetches
//! this once, caches it, and writes `gng_run` payloads with full autocomplete
//! and type reasoning.
//!
//! This is *for the LLM*, not the runtime. QuickJS runs plain JS — types are
//! stripped or simply ignored because the LLM writes straight JS.

use super::preamble::TOOL_BINDINGS;

/// Generate the .d.ts file as a string.
pub fn generate() -> String {
    let mut namespaces: std::collections::BTreeMap<&str, Vec<&super::preamble::ToolBinding>> =
        Default::default();
    for b in TOOL_BINDINGS {
        namespaces.entry(b.namespace).or_default().push(b);
    }

    let mut out = String::with_capacity(16 * 1024);

    out.push_str("// Ganglia Code Mode — type definitions for gng_run.\n");
    out.push_str("// Generated from the live tool registry.\n");
    out.push_str("//\n");
    out.push_str("// Usage inside gng_run({ code }):\n");
    out.push_str("//   const dead = gng.code.dead({ scope: 'src/' });\n");
    out.push_str("//   return dead.filter(d => d.score > 0.5);\n");
    out.push_str("//\n");
    out.push_str("// All tool calls are synchronous from JS (no await). The server\n");
    out.push_str("// runs the underlying async tool and blocks briefly.\n\n");

    // JSON value type
    out.push_str(
        "type Json = string | number | boolean | null | Json[] | { [k: string]: Json };\n\n",
    );

    // Each namespace
    out.push_str("declare const gng: {\n");
    for (ns, bindings) in &namespaces {
        out.push_str(&format!("  {}: {{\n", ns));
        for b in bindings {
            out.push_str(&format!(
                "    /** Dispatches to MCP tool `{}`. */\n",
                b.mcp_name
            ));
            out.push_str(&format!(
                "    {}(args?: Record<string, Json>): Json;\n",
                b.method
            ));
        }
        out.push_str("  };\n");
    }
    // Escape hatch for any tool not yet listed
    out.push_str("\n  /** Call any registered tool by its MCP name. */\n");
    out.push_str("  call(name: string, args?: Record<string, Json>): Json;\n");
    out.push_str("};\n");

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_generated() {
        let t = generate();
        assert!(t.contains("declare const gng:"));
        assert!(t.contains("code:"));
        assert!(t.contains("grep("));
        assert!(t.contains("dead("));
    }

    #[test]
    fn types_have_jsdoc_for_mcp_names() {
        let t = generate();
        assert!(t.contains("Dispatches to MCP tool `code_grep`"));
    }
}
