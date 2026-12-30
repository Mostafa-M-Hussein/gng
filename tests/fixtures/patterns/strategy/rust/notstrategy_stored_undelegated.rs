//! NEGATIVE (borderline): holds a single `Box<dyn Trait>` field but NEVER delegates to it.
//! The trait object is stored and only inspected for presence — no behavior is dispatched
//! through it, so this is not the strategy pattern in practice.

pub trait Plugin {
    fn execute(&self, input: &str) -> String;
}

pub struct EchoPlugin;
impl Plugin for EchoPlugin {
    fn execute(&self, input: &str) -> String {
        input.to_string()
    }
}

/// NOT a strategy: `maybe_plugin` is stored but never called; `run` ignores it entirely.
pub struct PluginHolder {
    maybe_plugin: Option<Box<dyn Plugin>>,
    invocations: u32,
}

impl PluginHolder {
    pub fn new(plugin: Box<dyn Plugin>) -> Self {
        Self {
            maybe_plugin: Some(plugin),
            invocations: 0,
        }
    }

    pub fn has_plugin(&self) -> bool {
        self.maybe_plugin.is_some()
    }

    /// Note: does NOT delegate to the stored plugin — just echoes locally.
    pub fn run(&mut self, input: &str) -> String {
        self.invocations += 1;
        format!("local:{input}")
    }
}
