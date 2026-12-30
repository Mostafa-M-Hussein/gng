use super::*;
use serde_json::Value;

impl McpServer {
    /// `code_patterns_detected` — list detected design-pattern instances
    /// (Singleton, …) with anchor symbol, confidence, and the signals that
    /// fired as evidence. Read-only and advisory; reads the derived
    /// `cg_pattern_instance` relation. Requires patterns to have been computed
    /// during indexing (`GL_PATTERNS=1`).
    pub(super) async fn tool_patterns_detected(&self, arguments: &Value) -> Result<String, String> {
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(50);
        let pattern_filter = arguments.get("pattern").and_then(|v| v.as_str());
        let min_conf = arguments
            .get("min_confidence")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);

        let store = self.store.read().await;
        let Some(cozo) = store.cozo() else {
            return Ok("code_patterns_detected requires the Cozo backend.".to_string());
        };

        let query = r#"?[pattern, name, file_path, sl, conf, evidence] :=
            *cg_pattern_instance{anchor_node: a, pattern, confidence: conf, evidence_json: evidence},
            *code_node{id: a, name, file_path, start_line: sl}"#;
        let rows = cozo.run_query(query).map_err(|e| e.to_string())?;

        let mut items: Vec<(String, String, String, i64, f64, String)> = Vec::new();
        for r in rows.rows {
            if r.len() < 6 {
                continue;
            }
            let pattern = crate::cozo_store::CozoStore::as_str(r[0].clone()).unwrap_or_default();
            let name = crate::cozo_store::CozoStore::as_str(r[1].clone()).unwrap_or_default();
            let file_path = crate::cozo_store::CozoStore::as_str(r[2].clone()).unwrap_or_default();
            let sl = crate::cozo_store::CozoStore::as_int(r[3].clone()).unwrap_or(0);
            let conf = crate::cozo_store::CozoStore::as_float(r[4].clone()).unwrap_or(0.0);
            let evidence = crate::cozo_store::CozoStore::as_str(r[5].clone()).unwrap_or_default();
            if conf < min_conf {
                continue;
            }
            if let Some(pf) = pattern_filter {
                if !pattern.eq_ignore_ascii_case(pf) {
                    continue;
                }
            }
            items.push((pattern, name, file_path, sl, conf, evidence));
        }

        if items.is_empty() {
            return Ok("No design patterns detected. (Pattern reasoning is \
                 feature-flagged: set GL_PATTERNS=1 and re-index to populate.)"
                .to_string());
        }

        items.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap_or(std::cmp::Ordering::Equal));
        let total = items.len();
        items.truncate(limit);

        let mut out = format!("{} pattern instance(s) detected", total);
        if total > items.len() {
            out.push_str(&format!(" (showing top {})", items.len()));
        }
        out.push_str(":\n\n");
        for (pattern, name, file_path, sl, conf, evidence) in &items {
            let (level, advice) = crate::pattern_reasoning::suggest::advice_for(pattern, *conf);
            let lvl = match level {
                crate::custom_rules::RuleLevel::Error => "error",
                crate::custom_rules::RuleLevel::Warning => "warning",
                crate::custom_rules::RuleLevel::Info => "info",
            };
            // start_line is the parser's 0-based row; +1 for human display.
            out.push_str(&format!(
                "{:<10} {:<26} {}:{}  (confidence {:.2})\n    evidence: {}\n    suggestion [{}]: {}\n",
                pattern,
                name,
                file_path,
                sl + 1,
                conf,
                evidence_signal_names(evidence),
                lvl,
                advice
            ));
        }
        out.push_str("\nAdvisory only — evidence-backed suggestions, never auto-applied.");
        Ok(out)
    }

    /// `code_pattern_fix` — propose an LLM God-Object split; preview by default,
    /// write only on `apply=true`. Behind `GL_PATTERNS_FIX`.
    pub(super) async fn tool_pattern_fix(&self, arguments: &Value) -> Result<String, String> {
        if !crate::pattern_reasoning::fix_enabled() {
            return Ok(
                "code_pattern_fix is disabled — set GL_PATTERNS_FIX=1 to enable.".to_string(),
            );
        }
        let provider = match crate::llm::create_provider() {
            Ok(Some(p)) => p,
            Ok(None) => {
                return Err(
                    "no LLM provider configured (set GL_TEXT_PROVIDER + provider env)".to_string(),
                );
            }
            Err(e) => return Err(format!("LLM provider init failed: {e}")),
        };
        self.tool_pattern_fix_with_provider(arguments, provider.as_ref())
            .await
    }

    /// Provider-injected core (tests pass a mock).
    pub(super) async fn tool_pattern_fix_with_provider(
        &self,
        arguments: &Value,
        provider: &dyn crate::llm::TextProvider,
    ) -> Result<String, String> {
        use crate::pattern_reasoning::fix::{self, FixKind};
        let name = arguments
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or("missing 'name' (the God-Object type to split)")?;
        let apply = arguments
            .get("apply")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let kind_str = arguments
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("GodObject");
        let fix_kind = FixKind::from_str(kind_str)?;

        // 1. resolve the detected God-Object -> its file.
        let file_path = {
            let store = self.store.read().await;
            let Some(cozo) = store.cozo() else {
                return Err("code_pattern_fix requires the Cozo backend.".to_string());
            };
            let pattern_name = fix_kind.pattern_name();
            let q = format!(
                "?[fp] := *cg_pattern_instance{{anchor_node: a, pattern: \"{pattern_name}\"}}, \
                 *code_node{{id: a, name: nm, file_path: fp}}, nm = \"{}\"",
                crate::cozo_store::CozoStore::esc(name)
            );
            let rows = cozo.run_query(&q).map_err(|e| e.to_string())?;
            rows.rows
                .first()
                .and_then(|r| crate::cozo_store::CozoStore::as_str(r[0].clone()))
                .ok_or_else(|| fix_kind.not_found_error(name))?
        };

        // 2. read the source file.
        let abs = self.project_root.join(&file_path);
        let original =
            std::fs::read_to_string(&abs).map_err(|e| format!("read {file_path} failed: {e}"))?;

        // 3. propose (LLM) -- fail-safe: any error writes nothing.
        // Gather caller files for ConsolidateSharedState (best-effort, capped at 5).
        let caller_files: Vec<(String, String)> = if matches!(
            fix_kind,
            FixKind::ConsolidateSharedState
        ) {
            let rows = {
                let store = self.store.read().await;
                match store.cozo() {
                    Some(cozo) => {
                        let caller_q = format!(
                            "?[caller_name, caller_fp] := *code_node{{id: a, name: nm}}, nm = \"{}\", *code_edge{{source: s, target: a, relation: \"CALLS\"}}, *code_node{{id: s, name: caller_name, file_path: caller_fp}}",
                            crate::cozo_store::CozoStore::esc(name)
                        );
                        cozo.run_query(&caller_q)
                            .map(|r| r.rows)
                            .unwrap_or_default()
                    }
                    None => Vec::new(),
                }
            };
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut files: Vec<(String, String)> = Vec::new();
            for row in rows {
                if files.len() >= 5 {
                    break;
                }
                if row.len() < 2 {
                    continue;
                }
                let Some(fp) = crate::cozo_store::CozoStore::as_str(row[1].clone()) else {
                    continue;
                };
                if fp == file_path || seen.contains(&fp) {
                    continue;
                }
                seen.insert(fp.clone());
                if let Ok(content) = std::fs::read_to_string(self.project_root.join(&fp)) {
                    files.push((fp, content));
                }
            }
            files
        } else {
            Vec::new()
        };
        let instantiation_count = caller_files.len();
        let (sys, user) = match fix_kind {
            FixKind::GodObject => fix::build_fix_prompt(name, &file_path, &original),
            FixKind::ConsolidateSharedState => fix::build_consolidate_prompt(
                name,
                &file_path,
                &original,
                instantiation_count,
                &caller_files,
            ),
        };
        let raw = provider
            .generate(&sys, &user, 2000)
            .map_err(|e| format!("LLM proposal failed (nothing changed): {e}"))?;
        let proposal = fix::parse_proposal(&raw)
            .map_err(|e| format!("LLM proposal unparseable (nothing changed): {e}"))?;

        // 4. render the preview (plan + diff per proposed file vs current content).
        let mut body = String::new();
        for t in &proposal.types {
            body.push_str(&format!("• {} — {}", t.name, t.responsibility));
            if !t.methods.is_empty() {
                body.push_str(&format!("  [methods: {}]", t.methods.join(", ")));
            }
            if !t.fields.is_empty() {
                body.push_str(&format!("  [fields: {}]", t.fields.join(", ")));
            }
            body.push('\n');
        }
        body.push('\n');
        for f in &proposal.files {
            let current =
                std::fs::read_to_string(self.project_root.join(&f.path)).unwrap_or_default();
            body.push_str(&fix::unified_diff(&f.path, &current, &f.content));
            body.push('\n');
        }

        if !apply {
            return Ok(format!(
                "{} (DRAFT — review before applying):\n\n{body}\n\
                 Nothing written. Re-run with apply=true to write, then code_build / code_test to verify.",
                fix_kind.preview_header(name)
            ));
        }
        // apply=true — validate ALL target paths, then write all-or-nothing.
        self.require_same_project_root()?;
        for f in &proposal.files {
            if f.path.trim().is_empty() {
                return Err("proposed path is empty".to_string());
            }
            let pb = std::path::Path::new(&f.path);
            if pb.is_absolute()
                || pb
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "unsafe proposed path '{}' (must be repo-relative, no '..')",
                    f.path
                ));
            }
            // Authoritative containment: canonicalize so a Windows-rooted path or an
            // in-repo symlink can't resolve outside the project root.
            if !path_within(&self.project_root, &self.project_root.join(&f.path)) {
                return Err(format!(
                    "proposed path '{}' escapes the project root",
                    f.path
                ));
            }
        }
        let paths: Vec<&str> = proposal.files.iter().map(|f| f.path.as_str()).collect();
        self.check_danger_zone(&paths)?;
        // Snapshot each target's prior content (None = new file) for rollback, then
        // write all-or-nothing: on the first write error, restore every target to its
        // snapshot (rewrite prior content / remove newly-created files) and abort.
        // Snapshot each target's prior content for rollback. Distinguish "new file"
        // (does not exist -> None) from "existing" via exists(); if an existing target
        // is unreadable (binary/non-UTF-8/perm), abort pre-flight rather than risk
        // deleting it on rollback (a None would be treated as "new" and removed).
        let mut snapshots: Vec<(std::path::PathBuf, Option<String>)> = Vec::new();
        for f in &proposal.files {
            let abs = self.project_root.join(&f.path);
            let prior = if abs.exists() {
                Some(std::fs::read_to_string(&abs).map_err(|e| {
                    format!("cannot snapshot '{}' for rollback safety: {e}", f.path)
                })?)
            } else {
                None
            };
            snapshots.push((abs, prior));
        }
        // Best-effort restore of the touched prefix; returns false if any restore failed
        // (so we don't falsely claim "nothing changed").
        let rollback = |snaps: &[(std::path::PathBuf, Option<String>)]| -> bool {
            let mut ok = true;
            for (path, prior) in snaps {
                let r = match prior {
                    Some(content) => std::fs::write(path, content),
                    // New file: undo means "ensure it's gone". Only remove if it was
                    // actually created (a never-created path can error with NotFound or
                    // NotADirectory — both mean nothing to undo).
                    None => {
                        if path.exists() {
                            std::fs::remove_file(path)
                        } else {
                            Ok(())
                        }
                    }
                };
                if r.is_err() {
                    ok = false;
                }
            }
            ok
        };
        let mut written = Vec::new();
        for (i, f) in proposal.files.iter().enumerate() {
            let abs = &snapshots[i].0;
            let res = (|| -> std::io::Result<()> {
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(abs, &f.content)
            })();
            if let Err(e) = res {
                // roll back only the prefix we touched (0..=i; i may be partially written).
                let restored = rollback(&snapshots[..=i]);
                let tail = if restored {
                    "rolled back, nothing changed"
                } else {
                    "ROLLBACK ALSO FAILED — the repo may be in a partial state; check git"
                };
                return Err(format!("write {} failed: {e} — {tail}", f.path));
            }
            written.push(f.path.clone());
        }
        Ok(format!(
            "Applied {} for `{name}` — wrote {} file(s):\n  {}\n\n\
             Run code_build / code_test to verify the split compiles and passes.",
            match fix_kind {
                FixKind::GodObject => "God-Object split",
                FixKind::ConsolidateSharedState => "consolidation",
            },
            written.len(),
            written.join("\n  ")
        ))
    }
}

/// True if `candidate` (which need not exist yet) resolves inside `root`. Canonicalizes
/// `root` and `candidate`'s nearest existing ancestor, so it catches symlink and
/// platform-rooted escapes a string check misses. Fail-closed: any canonicalize error
/// (incl. an unreadable root) returns false.
fn path_within(root: &std::path::Path, candidate: &std::path::Path) -> bool {
    let Ok(root_c) = root.canonicalize() else {
        return false;
    };
    let mut cur = candidate;
    loop {
        if let Ok(c) = cur.canonicalize() {
            return c.starts_with(&root_c);
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => return false,
        }
    }
}

/// Pull just the signal names out of an `evidence_json` array for display,
/// falling back to the raw JSON if it can't be parsed.
fn evidence_signal_names(evidence_json: &str) -> String {
    match serde_json::from_str::<Vec<Value>>(evidence_json) {
        Ok(items) => {
            let names: Vec<String> = items
                .iter()
                .filter_map(|v| v.get("signal").and_then(|s| s.as_str()).map(String::from))
                .collect();
            if names.is_empty() {
                evidence_json.to_string()
            } else {
                names.join(", ")
            }
        }
        Err(_) => evidence_json.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::McpServer;
    use crate::backend::Store;
    use crate::cozo_store::CozoStore;
    use crate::graph::GraphBuilder;
    use crate::parser::CodeParser;
    use serde_json::json;

    /// End-to-end: index real fixtures, run the pattern pipeline, then call the
    /// actual MCP tool and assert its rendered output (query + formatting +
    /// advisory suggestion line + pattern filter).
    #[tokio::test]
    async fn code_patterns_detected_returns_instances_with_evidence_and_advice() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let cozo = CozoStore::new_in_memory().unwrap();
        let mut parser = CodeParser::new();
        let builder = GraphBuilder::new();

        for path in [
            "tests/fixtures/patterns/rust/singleton_oncelock.rs",
            "tests/fixtures/patterns/rust/godobject_app_manager.rs",
        ] {
            let src = std::fs::read_to_string(root.join(path)).unwrap();
            let result = parser.parse(std::path::Path::new(path), &src).unwrap();
            let changes = builder.build(&result);
            cozo.apply_changes_insert_only(&changes).unwrap();
        }
        crate::pattern_reasoning::run(&cozo, root).unwrap();

        let server = McpServer::new(Store::Cozo(cozo), std::env::temp_dir());
        let out = server.tool_patterns_detected(&json!({})).await.unwrap();

        assert!(out.contains("Singleton"), "lists the Singleton:\n{out}");
        assert!(out.contains("GodObject"), "lists the God-Object:\n{out}");
        assert!(out.contains("evidence:"), "shows evidence:\n{out}");
        assert!(
            out.contains("suggestion ["),
            "shows advisory suggestion:\n{out}"
        );
        assert!(out.contains("Advisory only"), "advisory framing:\n{out}");

        let only_sing = server
            .tool_patterns_detected(&json!({"pattern": "Singleton"}))
            .await
            .unwrap();
        assert!(only_sing.contains("Singleton"));
        assert!(
            !only_sing.contains("GodObject"),
            "pattern filter applied:\n{only_sing}"
        );
    }

    async fn test_server_with_godobject(
        name: &str,
        rel: &str,
        content: &str,
    ) -> (McpServer, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let abs = dir.path().join(rel);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&abs, content).unwrap();
        let cozo = CozoStore::new_in_memory().unwrap();
        let nlines = content.lines().count() as i64;
        cozo.run_mutable(&format!(
            "{{ ?[id, name, node_type, file_path, start_line, end_line] <- \
             [['god1','{name}','struct','{rel}',0,{nlines}]] \
             :put code_node {{id => name, node_type, file_path, start_line, end_line}} }}"
        ))
        .unwrap();
        cozo.run_mutable(
            "{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- \
             [['GodObject::god1','GodObject','god1',0.9000,'[]','','rust/thresholds']] \
             :put cg_pattern_instance {id => pattern, anchor_node, confidence, evidence_json, span, source} }",
        )
        .unwrap();
        let server = McpServer::new(Store::Cozo(cozo), dir.path().to_path_buf());
        (server, dir)
    }

    const SPLIT: &str = r#"{"types":[{"name":"BigA","responsibility":"holds a","methods":["geta"],"fields":["a"]}],
        "files":[{"path":"src/big.rs","content":"struct Big {}\n"},
                 {"path":"src/big_a.rs","content":"pub struct BigA { a: i32 }\n"}]}"#;

    #[tokio::test]
    async fn pattern_fix_preview_writes_nothing() {
        let (server, dir) =
            test_server_with_godobject("Big", "src/big.rs", "struct Big { a: i32 }\n").await;
        let out = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "Big", "apply": false}),
                &crate::llm::mock::MockTextProvider::new(SPLIT),
            )
            .await
            .unwrap();
        assert!(out.contains("--- a/src/big.rs"), "diff present:\n{out}");
        assert!(
            out.contains("+pub struct BigA"),
            "new file shown as additions:\n{out}"
        );
        assert!(
            out.contains("BigA — holds a"),
            "plan shows the split type:\n{out}"
        );
        assert!(
            !dir.path().join("src/big_a.rs").exists(),
            "nothing written on preview"
        );
    }

    #[tokio::test]
    async fn pattern_fix_errors_on_non_godobject() {
        let (server, _dir) =
            test_server_with_godobject("Big", "src/big.rs", "struct Big {}\n").await;
        let err = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "DoesNotExist"}),
                &crate::llm::mock::MockTextProvider::new("{}"),
            )
            .await
            .unwrap_err();
        assert!(err.contains("not a detected God-Object"), "got: {err}");
    }

    #[tokio::test]
    async fn pattern_fix_llm_down_errors_no_write() {
        let (server, dir) =
            test_server_with_godobject("Big", "src/big.rs", "struct Big {}\n").await;
        let err = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "Big", "apply": true}),
                &crate::llm::mock::MockTextProvider::failing("down"),
            )
            .await
            .unwrap_err();
        assert!(err.to_lowercase().contains("llm"), "got: {err}");
        assert!(!dir.path().join("src/big_a.rs").exists());
    }

    #[tokio::test]
    async fn pattern_fix_apply_writes_files() {
        let (server, dir) =
            test_server_with_godobject("Big", "src/big.rs", "struct Big { a: i32 }\n").await;
        let out = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "Big", "apply": true}),
                &crate::llm::mock::MockTextProvider::new(SPLIT),
            )
            .await
            .unwrap();
        assert!(out.contains("wrote"), "reports what was written:\n{out}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/big_a.rs")).unwrap(),
            "pub struct BigA { a: i32 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/big.rs")).unwrap(),
            "struct Big {}\n"
        );
    }

    #[tokio::test]
    async fn pattern_fix_apply_rejects_path_escape() {
        let (server, dir) =
            test_server_with_godobject("Big", "src/big.rs", "struct Big {}\n").await;
        let evil = r#"{"types":[],"files":[{"path":"../escape.rs","content":"pwn"}]}"#;
        let err = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "Big", "apply": true}),
                &crate::llm::mock::MockTextProvider::new(evil),
            )
            .await
            .unwrap_err();
        assert!(err.contains("unsafe proposed path"), "got: {err}");
        assert!(!dir.path().parent().unwrap().join("escape.rs").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pattern_fix_apply_rejects_symlink_escape() {
        let (server, dir) =
            test_server_with_godobject("Big", "src/big.rs", "struct Big {}\n").await;
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        // 'link/escape.rs' has no '..' and isn't absolute, so it passes the string check;
        // the canonical containment check must still reject it (it resolves outside).
        let evil = r#"{"types":[],"files":[{"path":"link/escape.rs","content":"pwn"}]}"#;
        let err = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "Big", "apply": true}),
                &crate::llm::mock::MockTextProvider::new(evil),
            )
            .await
            .unwrap_err();
        assert!(err.contains("escapes the project root"), "got: {err}");
        assert!(!outside.path().join("escape.rs").exists());
    }

    #[tokio::test]
    async fn pattern_fix_apply_rolls_back_on_write_failure() {
        let (server, dir) = test_server_with_godobject("Big", "src/big.rs", "ORIGINAL\n").await;
        // Third file's parent is `src/big.rs` (a FILE), so create_dir_all fails AFTER the
        // first (existing) file was rewritten and the second (new) file was created.
        let split = r#"{"types":[],"files":[
            {"path":"src/big.rs","content":"REWRITTEN\n"},
            {"path":"src/extracted.rs","content":"pub struct X {}\n"},
            {"path":"src/big.rs/nested.rs","content":"unreachable\n"}]}"#;
        let err = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "Big", "apply": true}),
                &crate::llm::mock::MockTextProvider::new(split),
            )
            .await
            .unwrap_err();
        assert!(err.contains("rolled back"), "got: {err}");
        // existing file restored to original; new file removed (all-or-nothing).
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/big.rs")).unwrap(),
            "ORIGINAL\n"
        );
        assert!(
            !dir.path().join("src/extracted.rs").exists(),
            "new file rolled back"
        );
    }

    async fn test_server_with_consolidate(
        name: &str,
        rel: &str,
        content: &str,
    ) -> (McpServer, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let abs = dir.path().join(rel);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&abs, content).unwrap();
        let cozo = CozoStore::new_in_memory().unwrap();
        let nlines = content.lines().count() as i64;
        cozo.run_mutable(&format!(
            "{{ ?[id, name, node_type, file_path, start_line, end_line] <- \
             [['cons1','{name}','struct','{rel}',0,{nlines}]] \
             :put code_node {{id => name, node_type, file_path, start_line, end_line}} }}"
        ))
        .unwrap();
        cozo.run_mutable(
            "{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- \
             [['ConsolidateSharedState::cons1','ConsolidateSharedState','cons1',0.7500,'[]','','rust/thresholds']] \
             :put cg_pattern_instance {id => pattern, anchor_node, confidence, evidence_json, span, source} }",
        )
        .unwrap();
        let server = McpServer::new(Store::Cozo(cozo), dir.path().to_path_buf());
        (server, dir)
    }

    #[tokio::test]
    async fn pattern_fix_unknown_kind_errors() {
        let (server, _dir) =
            test_server_with_godobject("Big", "src/big.rs", "struct Big {}\n").await;
        let err = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "Big", "kind": "NoSuchKind"}),
                &crate::llm::mock::MockTextProvider::new("{}"),
            )
            .await
            .unwrap_err();
        assert!(err.contains("unknown kind"), "got: {err}");
    }

    #[tokio::test]
    async fn pattern_fix_consolidate_preview_writes_nothing() {
        let (server, dir) = test_server_with_consolidate(
            "AppConfig",
            "src/app_config.rs",
            "pub struct AppConfig { db: String }\n",
        )
        .await;
        let proposal_json = r#"{"files":[
            {"path":"src/app_config.rs","content":"pub struct AppConfig { db: String }\npub static INSTANCE: OnceLock<AppConfig> = OnceLock::new();\n"}
        ]}"#;
        let out = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "AppConfig", "kind": "ConsolidateSharedState", "apply": false}),
                &crate::llm::mock::MockTextProvider::new(proposal_json),
            )
            .await
            .unwrap();
        assert!(out.contains("consolidation"), "wrong header:\n{out}");
        assert!(out.contains("OnceLock"), "diff must be present:\n{out}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/app_config.rs")).unwrap(),
            "pub struct AppConfig { db: String }\n",
            "preview must not write"
        );
    }

    #[tokio::test]
    async fn pattern_fix_consolidate_errors_on_non_opportunity() {
        let (server, _dir) = test_server_with_consolidate(
            "AppConfig",
            "src/app_config.rs",
            "pub struct AppConfig {}\n",
        )
        .await;
        let err = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "NoSuchType", "kind": "ConsolidateSharedState"}),
                &crate::llm::mock::MockTextProvider::new("{}"),
            )
            .await
            .unwrap_err();
        assert!(
            err.contains("ConsolidateSharedState"),
            "error must name the opportunity kind:\n{err}"
        );
    }

    #[tokio::test]
    async fn pattern_fix_consolidate_apply_writes_files() {
        let (server, dir) = test_server_with_consolidate(
            "AppConfig",
            "src/app_config.rs",
            "pub struct AppConfig { db: String }\n",
        )
        .await;
        let proposal_json = r#"{"files":[
            {"path":"src/app_config.rs","content":"pub struct AppConfig { db: String }\npub static GLOBAL: OnceLock<AppConfig> = OnceLock::new();\n"},
            {"path":"src/config_init.rs","content":"// init module\n"}
        ]}"#;
        let out = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "AppConfig", "kind": "ConsolidateSharedState", "apply": true}),
                &crate::llm::mock::MockTextProvider::new(proposal_json),
            )
            .await
            .unwrap();
        assert!(out.contains("wrote"), "apply must report wrote:\n{out}");
        assert!(
            dir.path().join("src/config_init.rs").exists(),
            "new file must be written"
        );
        assert!(
            std::fs::read_to_string(dir.path().join("src/app_config.rs"))
                .unwrap()
                .contains("OnceLock"),
            "anchor file must be rewritten"
        );
    }

    #[tokio::test]
    async fn pattern_fix_godobject_default_kind_unchanged() {
        let (server, _dir) =
            test_server_with_godobject("Big", "src/big.rs", "struct Big { a: i32 }\n").await;
        let split = r#"{"types":[{"name":"BigA","responsibility":"a","methods":[],"fields":["a"]}],
            "files":[{"path":"src/big.rs","content":"struct Big {}\n"},
                     {"path":"src/big_a.rs","content":"pub struct BigA { a: i32 }\n"}]}"#;
        let out = server
            .tool_pattern_fix_with_provider(
                &json!({"name": "Big"}),
                &crate::llm::mock::MockTextProvider::new(split),
            )
            .await
            .unwrap();
        assert!(
            out.contains("God-Object") || out.contains("split"),
            "default must be GodObject:\n{out}"
        );
    }
}
