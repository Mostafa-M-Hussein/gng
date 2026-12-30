// Prompt-component MCP handlers — "n8n for MCP agents".
//
// Exposes three tools:
//   code_prompt_components()              List the shipped components.
//   code_prompt_component(name, target)   Render one component into a
//                                          ready-to-paste Markdown prompt
//                                          with graph context auto-filled.
//   code_prompt_pipeline(preset|spec)     Chain components together — run a
//                                          named preset, or an inline spec
//                                          where the output of one step is
//                                          referenced via `$steps.<save_as>`
//                                          in the next step's inputs (n8n-style).
//
// Slot resolution defers to the existing `tool_*` methods on McpServer so
// the graph queries stay in one place — no duplication of caller/callee
// lookups.

use super::*;
use crate::prompt_components::{
    ComponentSpec, GNG_PREAMBLE, PipelineSpec, library, pipeline_presets, resolve_pipeline_refs,
};
use serde_json::{Value, json};
use std::collections::HashMap;

impl McpServer {
    /// CLI entry point for `gng prompt run <name> <target>`. Public so
    /// `main.rs` can call it without going through the JSON-RPC dispatcher;
    /// reuses the same `tool_prompt_component` code path the MCP server uses.
    pub async fn cli_render_prompt(&self, name: &str, target: &str) -> Result<String, String> {
        self.tool_prompt_component(&json!({ "name": name, "target": target }))
            .await
    }

    /// `code_prompt_components` — list the shipped library so an agent can
    /// pick a component by name.
    pub(super) async fn tool_prompt_components(&self, _args: &Value) -> Result<String, String> {
        let lib = library();
        let mut out = String::from(
            "# Prompt components\n\nReady-made prompt templates that auto-fill from the code graph.\n\n",
        );
        for c in &lib {
            out.push_str(&format!(
                "## `{}`\n{}\n\n**Inputs:** {}\n\n",
                c.name,
                c.description,
                c.inputs.join(", ")
            ));
        }
        out.push_str(
            "# Pipeline presets\n\nReady-to-run chains — no hand-authored spec needed.\n\n",
        );
        for p in pipeline_presets() {
            let steps = p
                .spec
                .steps
                .iter()
                .map(|s| s.component.as_str())
                .collect::<Vec<_>>()
                .join(" → ");
            out.push_str(&format!(
                "## `{}`\n{}\n\n**Chain:** {}\n\n",
                p.name, p.description, steps
            ));
        }
        out.push_str(
            "Run one: `code_prompt_component(name=\"…\", target=\"…\")`\n\
             Run a preset: `code_prompt_pipeline(preset=\"…\", args={\"target\": \"…\"})`\n\
             Build your own chain: `code_prompt_pipeline(spec={…})` — see the tool's schema.\n",
        );
        Ok(out)
    }

    /// `code_prompt_component` — render a single component into a Markdown
    /// prompt with `{{slot}}` placeholders filled from the graph.
    pub(super) async fn tool_prompt_component(&self, args: &Value) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'name' parameter")?;
        let target = args
            .get("target")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'target' parameter")?;

        let lib = library();
        let spec = lib.iter().find(|c| c.name == name).ok_or_else(|| {
            format!(
                "Unknown component '{name}'. Available: {}",
                lib.iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;

        self.render_component(spec, target, "").await
    }

    /// `code_prompt_pipeline` — run a sequence of components and concatenate
    /// the rendered outputs. Each step can save its output under a name so
    /// later steps can reference it via `$steps.<save_as>` or via the
    /// `{{previous_step}}` template slot.
    pub(super) async fn tool_prompt_pipeline(&self, args: &Value) -> Result<String, String> {
        // Either run a named preset or an inline spec. A preset is just a
        // pre-authored spec, so it resolves to the same PipelineSpec path.
        let spec: PipelineSpec = if let Some(name) = args.get("preset").and_then(|v| v.as_str()) {
            let presets = pipeline_presets();
            presets
                .into_iter()
                .find(|p| p.name == name)
                .map(|p| p.spec)
                .ok_or_else(|| {
                    format!(
                        "Unknown preset '{name}'. Available: {}",
                        pipeline_presets()
                            .iter()
                            .map(|p| p.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })?
        } else {
            let spec_value = args.get("spec").ok_or(
                "Missing 'spec' or 'preset' parameter (spec is an object with a 'steps' array)",
            )?;
            serde_json::from_value(spec_value.clone())
                .map_err(|e| format!("Invalid pipeline spec: {e}. Expected {{ steps: [...] }}"))?
        };

        if spec.steps.is_empty() {
            return Err("Pipeline has no steps".to_string());
        }

        let pipeline_args = args.get("args").cloned().unwrap_or_else(|| json!({}));

        let lib = library();
        let mut step_outputs: HashMap<String, String> = HashMap::new();
        let mut rendered = String::from("# Pipeline output\n\n");
        let mut previous_step: String = String::new();

        for (idx, step) in spec.steps.iter().enumerate() {
            let comp = lib
                .iter()
                .find(|c| c.name == step.component)
                .ok_or_else(|| {
                    format!(
                        "Step {} references unknown component '{}'",
                        idx + 1,
                        step.component
                    )
                })?;

            let resolved_inputs =
                resolve_pipeline_refs(&step.inputs, &pipeline_args, &step_outputs);

            let target = resolved_inputs
                .get("target")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    format!(
                        "Step {} ({}) missing required 'target' input",
                        idx + 1,
                        step.component
                    )
                })?;

            let step_output = self
                .render_component(comp, target, &previous_step)
                .await
                .map_err(|e| format!("Step {} ({}) failed: {e}", idx + 1, step.component))?;

            rendered.push_str(&format!(
                "## Step {} — `{}`\n\n{}\n\n---\n\n",
                idx + 1,
                step.component,
                step_output
            ));

            if let Some(name) = &step.save_as {
                step_outputs.insert(name.clone(), step_output.clone());
            }
            previous_step = step_output;
        }

        Ok(rendered)
    }

    /// Render one component with its slots filled. Pulled out of
    /// `tool_prompt_component` so the pipeline runner can reuse it. The
    /// GNG_PREAMBLE is prepended unconditionally so the downstream AI
    /// assistant is reminded — at the top of every prompt — to keep using
    /// `code_*` tools for follow-up lookups instead of falling back to raw
    /// Read/Grep.
    async fn render_component(
        &self,
        spec: &ComponentSpec,
        target: &str,
        previous_step: &str,
    ) -> Result<String, String> {
        let mut out = String::with_capacity(GNG_PREAMBLE.len() + spec.template.len());
        out.push_str(GNG_PREAMBLE);
        out.push_str(&spec.template);
        // Resolve slots in a fixed order. Each helper returns an empty placeholder
        // if the graph query fails so a missing tests file doesn't blow up the
        // whole render — the AI assistant downstream handles "none found" fine.
        out = out.replace("{{target}}", target);
        out = out.replace("{{previous_step}}", previous_step);

        // Signature — cheap, almost always available
        if out.contains("{{signature}}") {
            let sig = self
                .tool_get_code(&json!({ "name": target, "section": "signature" }))
                .await
                .unwrap_or_else(|e| format!("(could not resolve: {e})"));
            out = out.replace("{{signature}}", &sig);
        }

        if out.contains("{{body}}") {
            let body = self
                .tool_get_code(&json!({ "name": target }))
                .await
                .unwrap_or_else(|e| format!("(could not resolve: {e})"));
            out = out.replace("{{body}}", &body);
        }

        if out.contains("{{callers}}") {
            let callers = self
                .tool_callers(&json!({ "name": target }))
                .await
                .unwrap_or_else(|e| format!("(could not resolve: {e})"));
            out = out.replace("{{callers}}", &callers);
        }

        if out.contains("{{callees}}") {
            let callees = self
                .tool_callees(&json!({ "name": target }))
                .await
                .unwrap_or_else(|e| format!("(could not resolve: {e})"));
            out = out.replace("{{callees}}", &callees);
        }

        if out.contains("{{related}}") {
            let related = self
                .tool_related(&json!({ "name": target }))
                .await
                .unwrap_or_else(|e| format!("(could not resolve: {e})"));
            out = out.replace("{{related}}", &related);
        }

        if out.contains("{{tests}}") {
            // tool_test_for is on a different handler file; degrade gracefully
            // if the lookup fails so the render still succeeds.
            let tests = self
                .tool_test_for(&json!({ "name": target }))
                .await
                .unwrap_or_else(|e| format!("(no tests found: {e})"));
            out = out.replace("{{tests}}", &tests);
        }

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::super::McpServer;
    use crate::graph::{EdgeRelation, GraphEdge, GraphNode};
    use serde_json::json;

    fn node(id: &str, name: &str, file: &str) -> GraphNode {
        GraphNode {
            id: id.to_string(),
            name: name.to_string(),
            kind: "FUNCTION".to_string(),
            file_path: file.to_string(),
            start_line: 1,
            end_line: 10,
            start_col: 0,
            end_col: 0,
            signature: Some(format!("fn {name}()")),
            return_type: None,
            decorators: vec![],
            framework_role: None,
        }
    }

    fn calls(source: &str, target: &str) -> GraphEdge {
        GraphEdge {
            source_id: source.to_string(),
            target_id: target.to_string(),
            relation: EdgeRelation::Calls,
            target_name: None,
            call_line: 0,
        }
    }

    // Server seeded with alpha_caller → beta_target → gamma_callee so the
    // graph-backed slots ({{callers}}, {{callees}}) have real names to fill.
    fn seeded_server() -> McpServer {
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        // alpha_caller lives in a different file so it survives the
        // same-file caller filter in get_callers; the target + callee share a file.
        cozo.bulk_insert_nodes(&[
            node("n1", "alpha_caller", "src/b.rs"),
            node("n2", "beta_target", "src/a.rs"),
            node("n3", "gamma_callee", "src/a.rs"),
        ])
        .unwrap();
        cozo.bulk_insert_edges(&[calls("n1", "n2"), calls("n2", "n3")])
            .unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        McpServer::new(store, std::env::temp_dir())
    }

    #[tokio::test]
    async fn render_prepends_preamble_and_fills_every_slot() {
        let s = seeded_server();
        let out = s
            .tool_prompt_component(&json!({ "name": "explain_function", "target": "beta_target" }))
            .await
            .unwrap();
        // Preamble enforcement is always on top.
        assert!(
            out.contains("Use Ganglia (`gng`) MCP tools"),
            "preamble missing"
        );
        // No template placeholder may survive a render.
        assert!(
            !out.contains("{{"),
            "unresolved slot left in output:\n{out}"
        );
        // Graph-backed slots filled from the seeded edges.
        assert!(
            out.contains("alpha_caller"),
            "caller slot not filled:\n{out}"
        );
        assert!(
            out.contains("gamma_callee"),
            "callee slot not filled:\n{out}"
        );
        // {{target}} substituted.
        assert!(out.contains("beta_target"));
    }

    #[tokio::test]
    async fn render_unknown_component_errors_with_available_list() {
        let s = seeded_server();
        let err = s
            .tool_prompt_component(&json!({ "name": "nope", "target": "beta_target" }))
            .await
            .unwrap_err();
        assert!(err.contains("Unknown component"), "{err}");
        assert!(
            err.contains("refactor_safely"),
            "should list available: {err}"
        );
    }

    #[tokio::test]
    async fn pipeline_preset_runs_all_steps() {
        let s = seeded_server();
        let out = s
            .tool_prompt_pipeline(
                &json!({ "preset": "diagnose_bug", "args": { "target": "beta_target" } }),
            )
            .await
            .unwrap();
        // diagnose_bug = explain_function → fix_bug, so both step headers appear.
        assert!(out.contains("Step 1 — `explain_function`"), "{out}");
        assert!(out.contains("Step 2 — `fix_bug`"), "{out}");
        assert!(!out.contains("{{"), "unresolved slot in pipeline output");
    }

    #[tokio::test]
    async fn pipeline_unknown_preset_errors() {
        let s = seeded_server();
        let err = s
            .tool_prompt_pipeline(&json!({ "preset": "ghost", "args": { "target": "x" } }))
            .await
            .unwrap_err();
        assert!(err.contains("Unknown preset"), "{err}");
    }

    #[tokio::test]
    async fn pipeline_without_spec_or_preset_errors() {
        let s = seeded_server();
        let err = s.tool_prompt_pipeline(&json!({})).await.unwrap_err();
        assert!(err.contains("Missing 'spec' or 'preset'"), "{err}");
    }

    #[tokio::test]
    async fn pipeline_step_missing_target_errors() {
        let s = seeded_server();
        let err = s
            .tool_prompt_pipeline(&json!({
                "spec": { "steps": [ { "component": "explain_function", "inputs": {} } ] }
            }))
            .await
            .unwrap_err();
        assert!(err.contains("missing required 'target'"), "{err}");
    }

    #[tokio::test]
    async fn pipeline_unknown_component_errors() {
        let s = seeded_server();
        let err = s
            .tool_prompt_pipeline(&json!({
                "spec": { "steps": [ { "component": "ghost", "inputs": { "target": "beta_target" } } ] }
            }))
            .await
            .unwrap_err();
        assert!(err.contains("unknown component"), "{err}");
    }
}
