//! Self-healing for a project's `.mcp.json` ganglia entry.
//!
//! `gng init` used to write the project's **absolute** path into the entry
//! (`args: ["mcp", "-p", "/abs/project"]`). `.mcp.json` is normally committed,
//! so that path travels: every `git worktree` of the repo inherits the parent
//! checkout's path and attaches to the wrong graph, and a teammate who clones
//! the repo gets a path that doesn't exist on their machine at all.
//!
//! The portable form is `command: "gng"` (resolved off PATH) plus a cwd-relative
//! `.` — a project-scoped MCP server is launched with cwd = the workspace root,
//! so `.` always follows whichever checkout is open.
//!
//! This module detects the old shape and rewrites it in place. It runs from
//! `gng doctor` (reports), `gng init` (repairs), and the SessionStart self-test
//! (repairs), so an already-broken config heals itself without anyone noticing
//! it was broken.
//!
//! One entry is deliberately left alone: `gng squad` writes an absolute `-p`
//! plus `GNG_GRAPH_SCOPE` into each agent worktree *on purpose*, so every agent
//! attaches to the parent repo's graph. `GNG_GRAPH_SCOPE` is the marker for
//! "this absolute path is intentional — hands off".

use std::path::Path;

use serde_json::Value;

/// Outcome of inspecting (and possibly rewriting) a `.mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heal {
    /// No readable `.mcp.json`, or it has no `ganglia` entry.
    NotPresent,
    /// Already portable — nothing to do.
    AlreadyPortable,
    /// Written by `gng squad`; the absolute path is deliberate.
    SquadManaged,
    /// Rewritten. `was` is the non-portable value we replaced, for reporting.
    Healed { was: String },
}

/// True for a filesystem path that pins the config to one machine: POSIX
/// absolute, a UNC share, or a Windows drive letter.
fn is_absolute_path(s: &str) -> bool {
    if s.starts_with('/') || s.starts_with("\\\\") {
        return true;
    }
    let b = s.as_bytes();
    b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// The flags that carry a project path; `gng mcp` also takes it positionally.
const PATH_FLAGS: [&str; 2] = ["-p", "--path-flag"];

/// Rewrite the `ganglia` entry of an already-parsed `.mcp.json` in place.
pub fn heal_value(root: &mut Value) -> Heal {
    let Some(entry) = root.pointer_mut("/mcpServers/ganglia") else {
        return Heal::NotPresent;
    };

    // `gng squad` marker — an absolute path here is the whole point.
    if entry
        .pointer("/env/GNG_GRAPH_SCOPE")
        .is_some_and(|v| !v.is_null())
    {
        return Heal::SquadManaged;
    }

    let mut was: Option<String> = None;

    // An absolute binary path breaks on any other machine (and on this one
    // after an npm prefix change). Bare `gng` resolves off PATH.
    if let Some(cmd) = entry.get("command").and_then(Value::as_str)
        && is_absolute_path(cmd)
        && Path::new(cmd)
            .file_stem()
            .is_some_and(|s| s.eq_ignore_ascii_case("gng"))
    {
        was = Some(cmd.to_string());
        entry["command"] = Value::String("gng".into());
    }

    if let Some(args) = entry.get_mut("args").and_then(Value::as_array_mut) {
        let old: Vec<String> = args
            .iter()
            .map(|a| a.as_str().unwrap_or_default().to_string())
            .collect();

        let mut rebuilt: Vec<String> = Vec::with_capacity(old.len());
        let mut i = 0;
        while i < old.len() {
            let arg = &old[i];
            // `-p /abs/path` — drop the flag *and* its value; the positional
            // `.` added below replaces it. (Dropping `-p` also dodges the
            // client re-parsing it as its own `--print` flag.)
            if PATH_FLAGS.contains(&arg.as_str()) && i + 1 < old.len() {
                was.get_or_insert_with(|| old[i + 1].clone());
                i += 2;
                continue;
            }
            if is_absolute_path(arg) {
                was.get_or_insert_with(|| arg.clone());
                rebuilt.push(".".into());
                i += 1;
                continue;
            }
            rebuilt.push(arg.clone());
            i += 1;
        }

        // Removing a `-p PATH` pair can leave the subcommand with no target.
        // Put the relative one back right after `mcp` so flag order is kept.
        if !rebuilt.iter().any(|a| a == ".")
            && let Some(pos) = rebuilt.iter().position(|a| a == "mcp")
        {
            rebuilt.insert(pos + 1, ".".into());
        }

        if rebuilt != old {
            *args = rebuilt.into_iter().map(Value::String).collect();
        }
    }

    match was {
        Some(was) => Heal::Healed { was },
        None => Heal::AlreadyPortable,
    }
}

/// Read `<project_root>/.mcp.json`, repair the ganglia entry, and write it back
/// only when something actually changed.
///
/// Never fails loudly: a missing, unreadable, or malformed file is
/// [`Heal::NotPresent`]. This runs on hot paths (session start) where a config
/// problem must not take the session down with it.
pub fn heal_file(project_root: &Path) -> Heal {
    let path = project_root.join(".mcp.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Heal::NotPresent;
    };
    let Ok(mut v) = serde_json::from_str::<Value>(&raw) else {
        return Heal::NotPresent;
    };

    let outcome = heal_value(&mut v);
    if let Heal::Healed { .. } = outcome
        && let Ok(out) = serde_json::to_string_pretty(&v)
    {
        // A failed write just means we heal again next time — don't escalate.
        let _ = std::fs::write(&path, out + "\n");
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args_of(v: &Value) -> Vec<String> {
        v.pointer("/mcpServers/ganglia/args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|x| x.as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn heals_p_flag_pointing_at_another_checkout() {
        let mut v = json!({"mcpServers":{"ganglia":{
            "command":"gng","args":["mcp","-p","/path/to/project"]}}});
        assert_eq!(
            heal_value(&mut v),
            Heal::Healed {
                was: "/path/to/project".into()
            }
        );
        assert_eq!(args_of(&v), vec!["mcp", "."]);
    }

    #[test]
    fn heals_absolute_binary_and_positional_path_keeping_other_flags() {
        let mut v = json!({"mcpServers":{"ganglia":{
            "command":"/usr/lib/node_modules/@ganglia/cli/bin/gng",
            "args":["--graph-port","6381","mcp","/root/demo_app","--compress","smart"],
            "env":{"GNG_MEMORY_SCOPE":"demo"}}}});
        assert!(matches!(heal_value(&mut v), Heal::Healed { .. }));
        assert_eq!(v["mcpServers"]["ganglia"]["command"], "gng");
        assert_eq!(
            args_of(&v),
            vec!["--graph-port", "6381", "mcp", ".", "--compress", "smart"]
        );
        // Unrelated env survives untouched.
        assert_eq!(
            v["mcpServers"]["ganglia"]["env"]["GNG_MEMORY_SCOPE"],
            "demo"
        );
    }

    #[test]
    fn leaves_squad_worktree_entries_alone() {
        let mut v = json!({"mcpServers":{"ganglia":{
            "command":"gng","args":["mcp","-p","/root/repo/.conductor/worktrees/a"],
            "env":{"GNG_GRAPH_SCOPE":"/root/repo"}}}});
        let before = v.clone();
        assert_eq!(heal_value(&mut v), Heal::SquadManaged);
        assert_eq!(v, before, "squad's deliberate absolute path must survive");
    }

    #[test]
    fn portable_entry_is_left_alone() {
        let mut v = json!({"mcpServers":{"ganglia":{"command":"gng","args":["mcp","."]}}});
        let before = v.clone();
        assert_eq!(heal_value(&mut v), Heal::AlreadyPortable);
        assert_eq!(v, before);
    }

    #[test]
    fn no_ganglia_entry_is_not_present() {
        let mut v = json!({"mcpServers":{"other":{"command":"node"}}});
        assert_eq!(heal_value(&mut v), Heal::NotPresent);
    }

    #[test]
    fn windows_drive_paths_count_as_absolute() {
        assert!(is_absolute_path("C:\\src\\repo"));
        assert!(is_absolute_path("\\\\share\\repo"));
        assert!(!is_absolute_path("."));
        assert!(!is_absolute_path("--compress"));
        assert!(!is_absolute_path("6381"));
    }

    #[test]
    fn heal_file_rewrites_on_disk_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("gng-heal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"ganglia":{"command":"gng","args":["mcp","-p","/nope/gone"]}}}"#,
        )
        .unwrap();

        assert!(matches!(heal_file(&dir), Heal::Healed { .. }));
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(args_of(&after), vec!["mcp", "."]);
        // Second pass is a no-op — no rewrite churn on every session start.
        assert_eq!(heal_file(&dir), Heal::AlreadyPortable);

        std::fs::remove_dir_all(&dir).ok();
    }
}
