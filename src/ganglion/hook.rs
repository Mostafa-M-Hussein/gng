use anyhow::Result;
use serde_json::Value;

const MARKER: &str = "# ganglion-book-hook";
const STOP_CMD: &str = "gng gg auto-capture # ganglion-book-hook";
const PROMPT_CMD: &str = "gng gg session-pointer # ganglion-book-hook";

use crate::intent::{read_settings, settings_path, write_settings};

fn command_block(command: &str) -> Value {
    serde_json::json!({ "hooks": [ { "type": "command", "command": command } ] })
}

fn inject(settings: &mut Value, event: &str, command: &str) {
    let obj = settings
        .as_object_mut()
        .expect("settings root must be object");
    let hooks = obj.entry("hooks").or_insert_with(|| serde_json::json!({}));
    let hooks = hooks.as_object_mut().expect("hooks must be object");
    let arr = hooks.entry(event).or_insert_with(|| serde_json::json!([]));
    let arr = arr.as_array_mut().expect("event entry must be array");
    // idempotent: drop any prior ganglion-book entry for this event first
    arr.retain(|e| !block_has_marker(e));
    arr.push(command_block(command));
}

fn block_has_marker(block: &Value) -> bool {
    block
        .get("hooks")
        .and_then(|h| h.as_array())
        .map(|inner| {
            inner.iter().any(|h| {
                h.get("command")
                    .and_then(|c| c.as_str())
                    .map(|c| c.contains(MARKER))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

fn remove(settings: &mut Value, event: &str) -> bool {
    let Some(hooks) = settings.get_mut("hooks").and_then(|v| v.as_object_mut()) else {
        return false;
    };
    let Some(arr) = hooks.get_mut(event).and_then(|v| v.as_array_mut()) else {
        return false;
    };
    let before = arr.len();
    arr.retain(|e| !block_has_marker(e));
    let changed = arr.len() != before;
    if arr.is_empty() {
        hooks.remove(event);
    }
    changed
}

pub fn install_book_hooks(scope: &str) -> Result<()> {
    let path = settings_path(scope)?;
    let mut settings = read_settings(&path)?;
    inject(&mut settings, "Stop", STOP_CMD);
    inject(&mut settings, "UserPromptSubmit", PROMPT_CMD);
    write_settings(&path, &settings)?;
    eprintln!(
        "Installed Ganglion book hooks (Stop + UserPromptSubmit) into {}",
        path.display()
    );
    Ok(())
}

pub fn uninstall_book_hooks(scope: &str) -> Result<bool> {
    let path = settings_path(scope)?;
    if !path.exists() {
        return Ok(false);
    }
    let mut settings = read_settings(&path)?;
    let a = remove(&mut settings, "Stop");
    let b = remove(&mut settings, "UserPromptSubmit");
    if settings
        .get("hooks")
        .and_then(|h| h.as_object())
        .map(|o| o.is_empty())
        .unwrap_or(false)
    {
        if let Some(root) = settings.as_object_mut() {
            root.remove("hooks");
        }
    }
    write_settings(&path, &settings)?;
    Ok(a || b)
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests mutate the process-global HOME env var. Serialize them with
    // the SHARED cross-module home_lock (memory/capture/autocapture tests mutate
    // HOME too), and restore HOME on drop so a tempdir never leaks into other
    // HOME-dependent tests (git in remote::, cozo in conductor::) run in parallel.
    use crate::local_memory::guard_home;
    use crate::local_memory::home_lock as env_lock;

    #[test]
    fn install_then_uninstall_round_trips() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = env_lock();
        let _home = guard_home();
        let dir = tempfile::tempdir().unwrap();
        // point HOME at the temp dir so "user" scope writes here
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        let sf = dir.path().join(".claude").join("settings.json");

        install_book_hooks("user").unwrap();
        let text = std::fs::read_to_string(&sf).unwrap();
        assert!(text.contains("Stop"));
        assert!(text.contains("UserPromptSubmit"));
        assert!(text.contains(MARKER));

        let changed = uninstall_book_hooks("user").unwrap();
        assert!(changed);
        let text = std::fs::read_to_string(&sf).unwrap();
        assert!(!text.contains(MARKER));
        // after uninstall, with no other hooks, the empty "hooks" object is removed
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&sf).unwrap()).unwrap();
        assert!(
            v.get("hooks").is_none(),
            "empty hooks object should be removed, got: {v}"
        );
    }

    #[test]
    fn install_preserves_unrelated_hooks() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _g = env_lock();
        let _home = guard_home();
        let dir = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        let claude = dir.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(
            claude.join("settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"my-own-thing"}]}]}}"#,
        )
        .unwrap();

        install_book_hooks("user").unwrap();
        let text = std::fs::read_to_string(claude.join("settings.json")).unwrap();
        assert!(text.contains("my-own-thing"));
        assert!(text.contains(STOP_CMD));
    }
}
