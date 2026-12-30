//! NEGATIVE (singleton near-miss): the struct literally has a field named
//! `instance`, but there is no single-instance semantics — it is just an id,
//! and the public constructor mints a new struct each call.

pub struct WidgetHandle {
    /// Misleading name: this is a per-widget instance id, not a global singleton.
    pub instance: u64,
    pub label: String,
}

impl WidgetHandle {
    /// Public constructor producing distinct handles every call.
    pub fn new(instance: u64, label: &str) -> Self {
        WidgetHandle { instance, label: label.to_string() }
    }

    pub fn id(&self) -> u64 {
        self.instance
    }
}
