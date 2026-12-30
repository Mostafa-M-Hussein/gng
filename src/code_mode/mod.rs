//! Code Mode — single-tool MCP interface that runs sandboxed JS
//!
//! Instead of exposing 53 individual tool schemas, Code Mode exposes one tool
//! (`gng_run`) that accepts a JS snippet. The snippet can call any of the 53
//! underlying tools via typed wrappers (`gng.code.*`, `gng.knowledge.*`, etc).
//!
//! Benefits:
//! - Schema tokens cut from ~10.6K → ~1.5K per session
//! - Intermediate tool results never re-enter Claude's context
//! - Multi-step workflows collapse to one turn

pub mod bridge;
pub mod preamble;
pub mod sandbox;
pub mod types;

pub use bridge::ToolDispatcher;
pub use sandbox::{SandboxLimits, run_sandboxed};
