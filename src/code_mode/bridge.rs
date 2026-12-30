//! Bridge — translates sandbox `__gng_call` invocations into real tool dispatch.
//!
//! The `ToolDispatcher` trait is implemented on the MCP server. From JS land
//! the call is synchronous; on the Rust side we use `tokio::runtime::Handle`
//! to block briefly on the async tool handlers.

/// Synchronous dispatch from the sandbox. Returns JSON string or error message.
pub trait ToolDispatcher: Send + Sync {
    fn dispatch_blocking(&self, tool_name: &str, args_json: &str) -> Result<String, String>;
}
