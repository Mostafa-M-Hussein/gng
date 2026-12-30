//! MCP handler for Conductor — semantic cross-worktree conflict detection.
//!
//! Exposes the agent-facing surface: an agent about to edit can ask whether its
//! current work semantically conflicts with other in-flight worktrees/refs.
use serde_json::Value;

impl super::McpServer {
    /// `code_worktree_conflicts` — does the current work semantically conflict
    /// with other in-flight worktrees/refs? `against` may be a single ref string
    /// or an array of refs; when omitted, every other git worktree is checked.
    pub(super) async fn tool_worktree_conflicts(
        &self,
        arguments: &Value,
    ) -> Result<String, String> {
        let against: Vec<String> = match arguments.get("against") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect(),
            _ => Vec::new(),
        };

        let pairs = crate::conductor::worktree_conflicts(self.project_root(), &against)
            .await
            .map_err(|e| e.to_string())?;
        Ok(crate::conductor::format_pairs(&pairs))
    }

    /// `code_claim_symbol` — place an advisory soft-lock on a symbol you're about
    /// to edit, so other agents/worktrees see it as in-flight. Claims expire by
    /// TTL and auto-clear once you commit (HEAD advances).
    pub(super) async fn tool_claim_symbol(&self, arguments: &Value) -> Result<String, String> {
        let symbol = arguments
            .get("symbol")
            .and_then(|v| v.as_str())
            .ok_or("Missing symbol")?;
        let ttl = arguments
            .get("ttl_seconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(crate::conductor::DEFAULT_CLAIM_TTL_SECS);
        let note = arguments
            .get("note")
            .and_then(|v| v.as_str())
            .map(String::from);

        let outcome = crate::conductor::claim_symbol(self.project_root(), symbol, ttl, note)
            .map_err(|e| e.to_string())?;

        if outcome.claimed {
            Ok(format!("Claimed `{symbol}`."))
        } else if let Some(e) = outcome.existing {
            let suffix = e.note.map(|n| format!(": {n}")).unwrap_or_default();
            Ok(format!(
                "`{symbol}` is already claimed by {} ({}s ago){suffix}.",
                e.worktree, e.age_seconds
            ))
        } else {
            Ok(format!("`{symbol}` not claimed."))
        }
    }

    /// `squad_say` — post a message to the group chat AS this agent. `from` is
    /// stamped from the worktree identity (no spoofing); an @mention or `to`
    /// targets one recipient, else it goes to everyone.
    pub(super) async fn tool_squad_say(&self, arguments: &Value) -> Result<String, String> {
        let text = arguments
            .get("text")
            .and_then(|v| v.as_str())
            .ok_or("Missing text")?;
        let to = arguments.get("to").and_then(|v| v.as_str());
        let thread = arguments
            .get("thread")
            .and_then(|v| v.as_str())
            .map(String::from);
        crate::conductor::chat::agent_say(self.project_root(), to, text, thread)
            .map_err(|e| e.to_string())
    }

    /// `squad_members` — the live roster, so an agent can discover teammates and
    /// @mention them. Lists every window + its task and the exact `squad_say`
    /// call to reach it, plus the human (named if a profile is set). This is what
    /// powers `@`-style discovery: call it before mentioning someone you're unsure
    /// of, so you use a real handle.
    pub(super) async fn tool_squad_members(&self, _arguments: &Value) -> Result<String, String> {
        let root = self.project_root();
        let (_session, agents) =
            crate::conductor::squad::load_agents(root).map_err(|e| e.to_string())?;
        let human = std::fs::read_to_string(root.join(".conductor").join("profile.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| {
                v.get("name")
                    .and_then(|n| n.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            });
        let mut out = match &human {
            Some(name) => {
                format!("Human: {name} — reach them with squad_say(to=\"human\", text=\"…\").\n")
            }
            None => "Human: present — reach them with squad_say(to=\"human\", text=\"…\").\n"
                .to_string(),
        };
        if agents.is_empty() {
            out.push_str("No agent teammates yet.");
            return Ok(out);
        }
        out.push_str(&format!("Teammates ({}):\n", agents.len()));
        for a in &agents {
            let title = if a.title.is_empty() {
                "(no task)"
            } else {
                &a.title
            };
            out.push_str(&format!(
                "- @{w} — {title} · call with squad_say(to=\"{w}\", text=\"…\")\n",
                w = a.window
            ));
        }
        Ok(out)
    }

    /// `squad_skill` — recommend (or add) a skill for this agent's task.
    pub(super) async fn tool_squad_skill(&self, arguments: &Value) -> Result<String, String> {
        let task = arguments
            .get("task")
            .and_then(|v| v.as_str())
            .ok_or("Missing task")?;
        let action = arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("recommend");
        crate::conductor::squad::agent_skill(self.project_root(), action, task)
            .map_err(|e| e.to_string())
    }

    /// Shell out to the `gng` binary (this same executable) with a headless squad
    /// subcommand, in the project root, capturing output. Mirrors how the desktop
    /// app drives squads without a TTY — the interactive `tui/attach/grid` paths
    /// need a terminal multiplexer, but `new --no-launch`, `ls`, `conflicts` do not.
    fn run_gng_squad(&self, args: &[&str]) -> Result<String, String> {
        let exe =
            std::env::current_exe().map_err(|e| format!("cannot locate the gng binary: {e}"))?;
        let out = std::process::Command::new(exe)
            .arg("squad")
            .args(args)
            .current_dir(self.project_root())
            .output()
            .map_err(|e| format!("failed to run squad command: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            let body = stdout.trim();
            Ok(if body.is_empty() {
                stderr.trim().to_string()
            } else {
                body.to_string()
            })
        } else {
            let msg = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            Err(format!("squad command failed: {msg}"))
        }
    }

    /// `squad_launch` — create a squad of AI agents HEADLESSLY (no terminal
    /// multiplexer): decompose `task`, spawn one agent per subtask in its own git
    /// worktree. Opt-in via GL_SQUAD_MCP because it starts autonomous processes;
    /// always `--no-launch`, never yolo, agent count capped.
    pub(super) async fn tool_squad_launch(&self, arguments: &Value) -> Result<String, String> {
        if !squad_mcp_enabled() {
            return Err(
                "Headless squad launch is off by default: it spawns autonomous agent \
                       processes and git worktrees. To enable it, set GL_SQUAD_MCP=1 in the \
                       environment of the gng MCP server, then call squad_launch again. You can \
                       inspect or message an existing squad any time with squad_status, \
                       squad_members and squad_say."
                    .to_string(),
            );
        }
        let task = arguments
            .get("task")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing task — describe the feature to split across agents")?;
        let agents = match arguments.get("agents") {
            Some(Value::Number(n)) => n
                .as_u64()
                .unwrap_or(0)
                .clamp(1, MAX_SQUAD_AGENTS)
                .to_string(),
            Some(Value::String(s)) if s.trim() == "auto" => "auto".to_string(),
            Some(Value::String(s)) => match s.trim().parse::<u64>() {
                Ok(n) if n > 0 => n.clamp(1, MAX_SQUAD_AGENTS).to_string(),
                _ => "auto".to_string(),
            },
            _ => "auto".to_string(),
        };
        // Creating worktrees is not launching. `squad new --no-launch` deliberately starts
        // no agent processes, so without this second step the tool would report success
        // having spawned nothing — the failure Phase 0 caught. `squad run` is the headless
        // start path (no tmux/zellij); if it fails, the `?` surfaces an error rather than
        // a cheerful message about worktrees.
        let created =
            self.run_gng_squad(&["new", "--no-launch", "--yes", "--agents", &agents, task])?;
        let started = self.run_gng_squad(&["run", "all"])?;
        // `agents` is a CEILING, not a floor: the decomposer merges work that doesn't
        // split, so asking for 2 can legitimately yield 1. Saying so beats a caller
        // silently believing it has more parallelism than it does.
        let actual = crate::conductor::squad::load_agents(self.project_root())
            .map(|(_, a)| a.len())
            .unwrap_or(0);
        let note = format!(
            "Squad root: {}\nRequested up to {} agent(s); the squad has {}. \
             `agents` is a maximum \u{2014} the decomposer creates fewer when the work \
             doesn't split into independent pieces.",
            self.project_root().display(),
            agents,
            actual
        );
        Ok(format!(
            "{}\n\n{}\n\n{}",
            created.trim(),
            started.trim(),
            note
        ))
    }

    /// `squad_add_member` — add ONE teammate to the CURRENT squad from inside an
    /// agent, when the work needs a hand the roster doesn't cover. Reuses the same
    /// engine as `gng squad add`: a fresh worktree + agent, with gng memory/config
    /// shared and the branch tracking the parent. Opt-in via GL_SQUAD_MCP because
    /// it spawns an autonomous process.
    pub(super) async fn tool_squad_add_member(&self, arguments: &Value) -> Result<String, String> {
        if !squad_mcp_enabled() {
            return Err(
                "Adding a squad member is off by default: it spawns an autonomous agent \
                 process and a git worktree. Set GL_SQUAD_MCP=1 in the gng MCP server's \
                 environment to enable it, then call squad_add_member again."
                    .to_string(),
            );
        }
        let task = arguments
            .get("task")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing task — describe the new member's job")?;
        // `squad add` creates the worktree and roster entry but starts nothing, so the
        // same false success applied here. `run all` is safe to call blanket: it skips
        // agents whose pid is still alive, so only the new member actually starts.
        let added = self.run_gng_squad(&["add", task])?;
        let started = self.run_gng_squad(&["run", "all"])?;
        Ok(format!("{}\n\n{}", added.trim(), started.trim()))
    }

    /// `squad_status` — the live roster + per-agent state as JSON, without a TTY.
    pub(super) async fn tool_squad_run(&self, arguments: &Value) -> Result<String, String> {
        if !squad_mcp_enabled() {
            return Err(
                "Starting squad agents is off by default: it spawns autonomous agent \
                        processes. Set GL_SQUAD_MCP=1 in the gng MCP server's environment, \
                        then call squad_run again."
                    .to_string(),
            );
        }
        // Default `all` matches the CLI. Safe to repeat: agents whose pid is still alive
        // are skipped, so calling this twice cannot fork a second process for one agent.
        let agent = arguments
            .get("agent")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("all");
        // The only headless way to reach an agent: squad_say and `squad send` both go
        // through tmux/zellij. With a message the agent resumes its prior session and
        // continues from where it left off rather than restarting the task.
        match arguments
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(msg) => self.run_gng_squad(&["run", agent, "--message", msg]),
            None => self.run_gng_squad(&["run", agent]),
        }
    }

    pub(super) async fn tool_squad_status(&self, _arguments: &Value) -> Result<String, String> {
        let raw = self.run_gng_squad(&["ls", "--json"])?;
        // Squad tools always act on the MCP server's own project root; there is no way to
        // target another repository. Say which one, or a caller cannot tell whose squad it
        // is looking at — and cannot tell that its own cwd is irrelevant here.
        let root = self.project_root().display().to_string();
        let parsed = serde_json::from_str::<Value>(&raw);
        match parsed {
            Ok(Value::Object(mut m)) => {
                m.insert("repo".to_string(), Value::String(root));
                Ok(serde_json::to_string_pretty(&Value::Object(m)).unwrap_or(raw))
            }
            Ok(other) => {
                let wrapped = serde_json::json!({ "repo": root, "squad": other });
                Ok(serde_json::to_string_pretty(&wrapped).unwrap_or(raw))
            }
            Err(_) => Ok(format!("Squad root: {root}\n{raw}")),
        }
    }

    /// `squad_conflicts` — semantic-conflict report across the squad's worktrees
    /// (merges git would call clean but that break the build).
    pub(super) async fn tool_squad_conflicts(&self, _arguments: &Value) -> Result<String, String> {
        self.run_gng_squad(&["conflicts"])
    }

    /// `conductor_ci` — semantic pre-merge gate. Answers: does merging `head`
    /// into `base` introduce a conflict git would call clean but that breaks the
    /// build (a contract change on one side that breaks callers on the other)?
    pub(super) async fn tool_conductor_ci(&self, arguments: &Value) -> Result<String, String> {
        let base = arguments
            .get("base")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing base ref")?;
        let head = arguments
            .get("head")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing head ref")?;
        let report = crate::conductor::run_ci(self.project_root(), base, head)
            .await
            .map_err(|e| e.to_string())?;
        if report.conflicts.is_empty() {
            return Ok(format!(
                "✓ no semantic conflicts merging {head} into {}",
                report.base
            ));
        }
        let mut out = format!(
            "⛔ {} semantic conflict(s) merging {head} into {}:\n",
            report.conflicts.len(),
            report.base
        );
        for c in &report.conflicts {
            out.push_str(&format!(
                "- [{:?}] {} — {}\n",
                c.severity, c.symbol, c.reason
            ));
        }
        Ok(out)
    }

    /// `conductor_suggest` — rank where in this codebase a feature belongs
    /// (semantic when an embedding index exists, else keyword).
    pub(super) async fn tool_conductor_suggest(&self, arguments: &Value) -> Result<String, String> {
        let feature = arguments
            .get("feature")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing feature description")?;
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(10)
            .clamp(1, 50) as usize;
        let suggestions = crate::conductor::suggest(self.project_root(), feature, limit)
            .await
            .map_err(|e| e.to_string())?;
        if suggestions.is_empty() {
            return Ok("No suggestions found.".to_string());
        }
        let mut out = format!("Where to build \"{feature}\":\n");
        for s in &suggestions {
            out.push_str(&format!(
                "- {} ({}:{}) · score {:.2} — {}\n",
                s.symbol, s.file, s.line, s.score, s.reason
            ));
        }
        Ok(out)
    }

    /// `conductor_plan` — an LLM implementation plan grounded in the real code
    /// (cites actual files/symbols).
    pub(super) async fn tool_conductor_plan(&self, arguments: &Value) -> Result<String, String> {
        let feature = arguments
            .get("feature")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing feature description")?;
        crate::conductor::plan(self.project_root(), feature)
            .await
            .map_err(|e| e.to_string())
    }

    /// `code_query` — run a READ-ONLY CozoScript/Datalog query directly against
    /// the code graph: the escape hatch for questions the purpose-built tools
    /// don't cover. Read-only is enforced twice — the query runs with immutable
    /// mutability (Cozo rejects writes) and mutation ops are refused up front.
    pub(super) async fn tool_query(&self, arguments: &Value) -> Result<String, String> {
        let script = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing query (a read-only CozoScript query)")?;
        if let Some(op) = query_mutation_op(script) {
            return Err(format!(
                "code_query is read-only — the mutation operation '{op}' is not allowed."
            ));
        }
        let store = self.store.read().await;
        match &*store {
            crate::backend::Store::Cozo(cozo) => {
                let rows = cozo
                    .run_query(script)
                    .map_err(|e| format!("query error: {e}"))?;
                let json = rows.into_json();
                serde_json::to_string_pretty(&json).map_err(|e| e.to_string())
            }
            _ => Err(
                "code_query is only available on the local Cozo backend (the default).".to_string(),
            ),
        }
    }

    /// Slice 5 — the dependency closure of a symbol, for graph-gated reuse.
    pub(super) async fn tool_closure(&self, arguments: &Value) -> Result<String, String> {
        let symbol = arguments
            .get("symbol")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing symbol — the root to compute the dependency closure for")?;
        let depth = arguments
            .get("depth")
            .and_then(|v| v.as_u64())
            .unwrap_or(4)
            .clamp(1, 12) as usize;
        let max_nodes = arguments
            .get("max_nodes")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let as_json = arguments
            .get("as_json")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let store = self.store.read().await;
        match &*store {
            crate::backend::Store::Cozo(cozo) => {
                let closure = crate::reuse::dependency_closure(cozo, symbol, depth, max_nodes)
                    .map_err(|e| e.to_string())?;
                if as_json {
                    serde_json::to_string_pretty(&closure).map_err(|e| e.to_string())
                } else {
                    Ok(crate::reuse::format_closure(&closure))
                }
            }
            _ => Err(
                "code_closure is only available on the local Cozo backend (the default)."
                    .to_string(),
            ),
        }
    }

    /// Slice 5 — cross-project compatibility diff. Takes a dependency closure
    /// captured (as JSON) in a *source* project and checks it against the ACTIVE
    /// (target) project's graph: which run-needs the target already provides,
    /// which must be ported, and whether the language gate passes.
    pub(super) async fn tool_compat_check(&self, arguments: &Value) -> Result<String, String> {
        let raw = arguments
            .get("closure")
            .ok_or("Missing closure — the JSON output of code_closure (as_json=true)")?;
        // Accept either a JSON object or a JSON string containing the object.
        let closure: crate::reuse::DependencyClosure = match raw {
            Value::String(s) => serde_json::from_str(s)
                .map_err(|e| format!("closure is not valid DependencyClosure JSON: {e}"))?,
            other => serde_json::from_value(other.clone())
                .map_err(|e| format!("closure is not a valid DependencyClosure object: {e}"))?,
        };
        let store = self.store.read().await;
        match &*store {
            crate::backend::Store::Cozo(cozo) => {
                let report =
                    crate::reuse::compatibility_check(cozo, &closure).map_err(|e| e.to_string())?;
                Ok(crate::reuse::format_compat_report(&report))
            }
            _ => Err(
                "code_compat_check is only available on the local Cozo backend (the default)."
                    .to_string(),
            ),
        }
    }

    /// Lazily create (once) and borrow the session-scoped reasoning graph.
    fn with_session_graph<T>(
        &self,
        f: impl FnOnce(&crate::session_memory::SessionMemory) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self
            .session_graph
            .lock()
            .map_err(|_| "session graph lock poisoned".to_string())?;
        if guard.is_none() {
            *guard = Some(crate::session_memory::SessionMemory::new().map_err(|e| e.to_string())?);
        }
        f(guard.as_ref().expect("session graph initialized above"))
    }

    /// `note` — record a typed node (decision/fact/question/entity/…) in the
    /// session reasoning graph, with optional typed links to other nodes. The
    /// agent's growing, traversable memory of the current chat.
    /// Slice 2 — auto-capture: piggyback on the dispatcher to record *what* the
    /// agent touched into the session reasoning graph, with no agent discipline
    /// required. Builds an attention trail (`THEN` edges between consecutive
    /// subjects), not the *why* — pair with explicit `note` for rationale.
    /// Best-effort: every failure is swallowed so a capture can never break a
    /// tool call. Disable with `GL_SESSION_CAPTURE=0`.
    pub(super) fn capture_tool_call(&self, tool_name: &str, arguments: &Value) {
        if !session_capture_enabled() || is_meta_tool(tool_name) {
            return;
        }
        let subject = match capture_subject(tool_name, arguments) {
            Some(s) => s,
            None => return,
        };
        let sid = crate::session_memory::slug(&subject);
        if sid.is_empty() {
            return;
        }
        // Swap the trail pointer under its own lock, released before we touch the
        // graph, so the two mutexes are never held at the same time.
        let prev = match self.last_capture.lock() {
            Ok(mut last) => {
                let prev = last.clone();
                *last = Some(sid.clone());
                prev
            }
            Err(_) => return,
        };
        let do_maint = self
            .capture_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            % 64
            == 63;
        let ts = now_secs();
        let _ = self.with_session_graph(|g| {
            g.note(&sid, "entity", &subject, ts)
                .map_err(|e| e.to_string())?;
            if let Some(prev) = &prev {
                if prev != &sid {
                    g.link(prev, "THEN", &sid).map_err(|e| e.to_string())?;
                }
            }
            if do_maint {
                g.maintain(ts);
            }
            Ok::<(), String>(())
        });
    }

    pub(super) async fn tool_note(&self, arguments: &Value) -> Result<String, String> {
        let text = arguments
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing text — what to remember")?;
        let kind = arguments
            .get("kind")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("note");
        let id = arguments
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| crate::session_memory::slug(text));
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let links = arguments.get("links").and_then(|v| v.as_array()).cloned();
        self.with_session_graph(|g| {
            g.note(&id, kind, text, ts).map_err(|e| e.to_string())?;
            if let Some(links) = links {
                for l in &links {
                    let to = l
                        .get("to")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let rel = l.get("rel").and_then(|v| v.as_str()).unwrap_or("RELATED");
                    if let Some(to) = to {
                        g.link(&id, rel, to).map_err(|e| e.to_string())?;
                    }
                }
            }
            Ok(format!("noted [{kind}] #{id}"))
        })
    }

    /// `remember` — recall from the session reasoning graph: find an entry node
    /// matching the query and return its one-hop neighborhood (relations in and
    /// out) — recall by traversal, not a flat text match.
    pub(super) async fn tool_remember(&self, arguments: &Value) -> Result<String, String> {
        let query = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(8)
            .clamp(1, 25) as usize;
        match query {
            Some(q) => self.with_session_graph(|g| g.remember(q, limit).map_err(|e| e.to_string())),
            None => {
                // No query — return the salience digest (what's most on-attention now).
                let now = now_secs();
                self.with_session_graph(|g| g.digest(now, limit).map_err(|e| e.to_string()))
            }
        }
    }
}

/// Hard cap on agents a single headless `squad_launch` may spawn.
/// Auto-capture is on by default; `GL_SESSION_CAPTURE=0|false|off` disables it.
fn session_capture_enabled() -> bool {
    !matches!(
        std::env::var("GL_SESSION_CAPTURE").ok().as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Meta / memory / whole-project tools carry no navigational subject worth
/// trailing — skip them so the graph stays an attention trail, not a call log.
fn is_meta_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "gng_run"
            | "note"
            | "remember"
            | "code_memory"
            | "code_checkpoint"
            | "code_agenda"
            | "intent_classify"
            | "code_overview"
            | "code_summary"
            | "code_projects"
            | "code_config"
    )
}

/// Pull the primary subject out of a tool's arguments — the symbol, pattern,
/// query, or route the call is *about*. Returns None when there is nothing
/// navigational to record (e.g. code_exec, code_build), which naturally filters
/// those calls out of the trail.
fn capture_subject(_tool_name: &str, arguments: &Value) -> Option<String> {
    const KEYS: &[&str] = &[
        "name",
        "symbol",
        "old",
        "route",
        "pattern",
        "query",
        "feature",
        "table",
        "type_name",
        "subject",
        "file",
        "path",
    ];
    for k in KEYS {
        if let Some(s) = arguments.get(*k).and_then(|v| v.as_str()) {
            let s = s.trim();
            if s.len() >= 2 {
                return Some(s.chars().take(80).collect());
            }
        }
    }
    None
}

const MAX_SQUAD_AGENTS: u64 = 6;

/// Headless squad launch is opt-in: it starts autonomous processes, so it stays
/// off unless GL_SQUAD_MCP is explicitly set truthy.
fn squad_mcp_enabled() -> bool {
    std::env::var("GL_SQUAD_MCP")
        .map(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}

/// The first Cozo mutation operation present in a query, if any — defense in
/// depth on top of the immutable execution the read-only code_query path uses.
fn query_mutation_op(script: &str) -> Option<&'static str> {
    const MUTATION_OPS: [&str; 6] = [":put", ":rm", ":create", ":replace", ":ensure", "::remove"];
    let lowered = script.to_ascii_lowercase();
    MUTATION_OPS.into_iter().find(|op| lowered.contains(op))
}

#[cfg(test)]
mod query_guard_tests {
    use super::query_mutation_op;

    #[test]
    fn allows_read_queries() {
        assert!(query_mutation_op("?[n] := *code_node{name: n}").is_none());
        assert!(query_mutation_op("?[a,b] := *code_edge{source: a, target: b}").is_none());
    }

    #[test]
    fn rejects_mutations_case_insensitively() {
        assert_eq!(query_mutation_op(":rm code_node {id}"), Some(":rm"));
        assert_eq!(query_mutation_op(":put code_node {id => 1}"), Some(":put"));
        assert_eq!(
            query_mutation_op("?[x] := x = 1 :REPLACE foo {}"),
            Some(":replace")
        );
        assert!(query_mutation_op("::REMOVE code_node").is_some());
    }
}

#[cfg(test)]
mod capture_tests {
    use super::super::McpServer;
    use super::{capture_subject, is_meta_tool};
    use serde_json::json;

    fn make_server() -> McpServer {
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        McpServer::new(store, std::env::temp_dir())
    }

    #[test]
    fn subject_extracted_by_priority() {
        assert_eq!(
            capture_subject("code_get", &json!({"name": "foo_bar"})).as_deref(),
            Some("foo_bar")
        );
        assert_eq!(
            capture_subject("code_grep", &json!({"pattern": "TODO_MARK"})).as_deref(),
            Some("TODO_MARK")
        );
        assert_eq!(
            capture_subject("code_search", &json!({"query": "auth flow"})).as_deref(),
            Some("auth flow")
        );
        // No navigational key — nothing to trail (code_exec/build get filtered out).
        assert_eq!(capture_subject("code_exec", &json!({"cmd": "ls"})), None);
        // One-character subjects are noise.
        assert_eq!(capture_subject("code_get", &json!({"name": "x"})), None);
    }

    #[test]
    fn meta_tools_are_skipped() {
        assert!(is_meta_tool("gng_run"));
        assert!(is_meta_tool("note"));
        assert!(is_meta_tool("code_memory"));
        assert!(!is_meta_tool("code_get"));
        assert!(!is_meta_tool("code_callers"));
    }

    #[tokio::test]
    async fn capture_builds_attention_trail() {
        let s = make_server();
        s.capture_tool_call("code_get", &json!({"name": "SessionMemory"}));
        s.capture_tool_call("code_callers", &json!({"name": "dispatch_raw_tool"}));
        let r = s
            .with_session_graph(|g| g.remember("sessionmemory", 10).map_err(|e| e.to_string()))
            .unwrap();
        assert!(r.contains("SessionMemory"), "entity node recorded: {r}");
        assert!(
            r.contains("THEN") && r.contains("dispatch_raw_tool"),
            "attention trail links to the next observation: {r}"
        );
    }

    #[tokio::test]
    async fn meta_and_subjectless_calls_record_nothing() {
        let s = make_server();
        s.capture_tool_call("gng_run", &json!({"code": "return 1"}));
        s.capture_tool_call("code_exec", &json!({"cmd": "ls"}));
        let r = s
            .with_session_graph(|g| g.remember("gng_run", 10).map_err(|e| e.to_string()))
            .unwrap();
        assert!(
            r.to_lowercase().contains("nothing"),
            "nothing captured: {r}"
        );
    }
}
