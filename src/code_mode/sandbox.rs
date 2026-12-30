//! QuickJS sandbox — runs untrusted JS with memory + time limits.
//!
//! The only non-stdlib capability injected into the sandbox is `__gng_call`,
//! which dispatches to registered tool handlers on the Rust side. QuickJS has
//! no filesystem, network, or process access by default, so the only escape
//! hatch is the bridge — and the bridge only accepts registered tool names.

use rquickjs::{CatchResultExt, Context, Function, Runtime, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;

use super::bridge::ToolDispatcher;

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("sandbox init failed: {0}")]
    Init(String),
    #[error("JS error: {0}")]
    Js(String),
    #[error("timeout after {0:?}")]
    Timeout(Duration),
    #[error("memory limit exceeded")]
    OutOfMemory,
}

#[derive(Clone, Debug)]
pub struct SandboxLimits {
    pub memory_bytes: usize,
    pub timeout: Duration,
    pub stack_bytes: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            memory_bytes: 256 * 1024 * 1024, // 256 MB
            timeout: Duration::from_secs(30),
            stack_bytes: 1024 * 1024, // 1 MB
        }
    }
}

/// Execute a JS snippet with the given tool dispatcher. Returns the final
/// value of the script as a JSON string.
///
/// The script is wrapped automatically so users can write:
/// ```js
/// const dead = gng.code.dead({});
/// return dead.filter(d => d.score > 0.5);
/// ```
/// The wrapper turns that into an IIFE and JSON-stringifies the return value.
pub fn run_sandboxed(
    user_code: &str,
    preamble: &str,
    dispatcher: Arc<dyn ToolDispatcher>,
    limits: SandboxLimits,
) -> Result<String, SandboxError> {
    let runtime = Runtime::new().map_err(|e| SandboxError::Init(e.to_string()))?;

    // Enforce memory + stack limits at the VM level
    runtime.set_memory_limit(limits.memory_bytes);
    runtime.set_max_stack_size(limits.stack_bytes);

    // Time-based interrupt handler — QuickJS checks this periodically
    let start = Instant::now();
    let timeout = limits.timeout;
    runtime.set_interrupt_handler(Some(Box::new(move || start.elapsed() > timeout)));

    let context = Context::full(&runtime).map_err(|e| SandboxError::Init(e.to_string()))?;

    let dispatcher_for_closure = dispatcher.clone();
    // Capture the real tool error out-of-band: when the closure throws, rquickjs
    // mangles the message into "Error converting from js 'Error' into type 'Error'".
    let tool_err: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let tool_err_w = tool_err.clone();

    let result: Result<String, SandboxError> = context.with(|ctx| {
        // Inject __gng_call(name, args_json) → result_json
        let globals = ctx.globals();
        let cg_call = Function::new(
            ctx.clone(),
            move |tool_name: String, args_json: String| -> rquickjs::Result<String> {
                dispatcher_for_closure
                    .dispatch_blocking(&tool_name, &args_json)
                    .map_err(|e| {
                        // Pass tool errors back to JS as thrown exceptions
                        let msg = format!("tool {} failed: {}", tool_name, e);
                        if let Ok(mut slot) = tool_err_w.lock() {
                            *slot = Some(msg.clone());
                        }
                        rquickjs::Error::new_from_js_message("Error", "Error", msg)
                    })
            },
        )
        .map_err(|e| SandboxError::Init(e.to_string()))?;

        globals
            .set("__gng_call", cg_call)
            .map_err(|e| SandboxError::Init(e.to_string()))?;

        // Run preamble (defines the gng namespace via __gng_call wrappers)
        ctx.eval::<(), _>(preamble)
            .catch(&ctx)
            .map_err(|e| SandboxError::Js(format!("preamble: {}", e)))?;

        // Wrap user code so "return x" works at top level
        let wrapped = format!("JSON.stringify((function(){{ {} }})() ?? null)", user_code);

        let result: Value = ctx.eval(wrapped).catch(&ctx).map_err(|e| {
            let msg = format!("{}", e);
            // Prefer the real tool error captured out-of-band over the mangled
            // rquickjs conversion artifact ("Error converting from js 'Error'
            // into type 'Error': ..."). Only substitute when the surfaced
            // message is that artifact (or still carries the tool-failure
            // prefix): a user-thrown JS error after a *caught* tool failure
            // must win over the stale captured slot.
            let captured = tool_err.lock().ok().and_then(|mut s| s.take());
            if let Some(real) = captured
                && (msg.contains("Error converting from js") || msg.contains("tool "))
            {
                return SandboxError::Js(real);
            }
            // Distinguish timeout / OOM from user JS errors

            if msg.contains("interrupted") {
                SandboxError::Timeout(limits.timeout)
            } else if msg.contains("out of memory") {
                SandboxError::OutOfMemory
            } else {
                SandboxError::Js(msg)
            }
        })?;

        let out: String = result
            .get::<String>()
            .map_err(|e| SandboxError::Js(e.to_string()))?;
        Ok(out)
    });

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_mode::bridge::ToolDispatcher;
    use std::sync::Arc;

    struct MockDispatcher;
    impl ToolDispatcher for MockDispatcher {
        fn dispatch_blocking(&self, name: &str, args: &str) -> Result<String, String> {
            match name {
                "echo" => Ok(args.to_string()),
                "add" => {
                    #[derive(serde::Deserialize)]
                    struct Args {
                        a: i32,
                        b: i32,
                    }
                    let a: Args = serde_json::from_str(args).map_err(|e| e.to_string())?;
                    Ok(serde_json::to_string(&(a.a + a.b)).unwrap())
                }
                _ => Err(format!("unknown tool: {}", name)),
            }
        }
    }

    #[test]
    fn basic_eval() {
        let d = Arc::new(MockDispatcher);
        let out = run_sandboxed("return 1 + 2", "", d, SandboxLimits::default()).unwrap();
        assert_eq!(out, "3");
    }

    #[test]
    fn bridge_dispatch() {
        let d = Arc::new(MockDispatcher);
        let preamble = r#"
            const gng = {
                echo: (obj) => JSON.parse(__gng_call('echo', JSON.stringify(obj))),
                add: (obj) => JSON.parse(__gng_call('add', JSON.stringify(obj))),
            };
        "#;
        let out = run_sandboxed(
            "return gng.add({a: 10, b: 5})",
            preamble,
            d,
            SandboxLimits::default(),
        )
        .unwrap();
        assert_eq!(out, "15");
    }

    #[test]
    fn chained_calls() {
        let d = Arc::new(MockDispatcher);
        let preamble = r#"
            const gng = {
                add: (obj) => JSON.parse(__gng_call('add', JSON.stringify(obj))),
            };
        "#;
        let out = run_sandboxed(
            "let sum = 0; for (let i = 1; i <= 3; i++) sum = gng.add({a: sum, b: i}); return sum",
            preamble,
            d,
            SandboxLimits::default(),
        )
        .unwrap();
        assert_eq!(out, "6"); // 1+2+3
    }

    #[test]
    fn no_fs_access() {
        let d = Arc::new(MockDispatcher);
        let result =
            run_sandboxed("return typeof require", "", d, SandboxLimits::default()).unwrap();
        // require should not exist
        assert_eq!(result, "\"undefined\"");
    }

    #[test]
    fn no_fetch() {
        let d = Arc::new(MockDispatcher);
        let result = run_sandboxed("return typeof fetch", "", d, SandboxLimits::default()).unwrap();
        assert_eq!(result, "\"undefined\"");
    }

    // ── tool-error propagation (audit issue 02) ───────────────────────────

    #[test]
    fn tool_error_surfaces_real_message() {
        let d = Arc::new(MockDispatcher);
        let preamble = r#"
            const gng = {
                nope: (obj) => JSON.parse(__gng_call('nope', JSON.stringify(obj))),
            };
        "#;
        let err = run_sandboxed("return gng.nope({})", preamble, d, SandboxLimits::default())
            .unwrap_err();
        let msg = format!("{}", err);
        // The dispatcher's real reason must survive the JS→host boundary —
        // not the rquickjs artifact "Error converting from js 'Error' into
        // type 'Error': ..." with the reason truncated away.
        assert!(
            msg.contains("unknown tool: nope"),
            "real tool error lost, got: {msg}"
        );
        assert!(
            !msg.contains("Error converting from js"),
            "mangled artifact leaked through: {msg}"
        );
    }

    #[test]
    fn caught_tool_error_does_not_mask_later_js_error() {
        let d = Arc::new(MockDispatcher);
        let preamble = r#"
            const gng = {
                nope: (obj) => JSON.parse(__gng_call('nope', JSON.stringify(obj))),
            };
        "#;
        // User JS handles the tool failure, then fails on its own — the
        // stale captured tool error must not replace the user's error.
        let err = run_sandboxed(
            "try { gng.nope({}) } catch (e) {} throw new Error('my own error')",
            preamble,
            d,
            SandboxLimits::default(),
        )
        .unwrap_err();
        let msg = format!("{}", err);
        assert!(
            msg.contains("my own error"),
            "user JS error masked by stale tool error, got: {msg}"
        );
    }
}
