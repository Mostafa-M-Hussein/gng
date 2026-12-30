//! NEGATIVE: has a `build()` method but NO chained setters — it is a single-shot
//! factory, not a step-by-step builder. One call, all args, done.

#[derive(Debug, Clone)]
pub struct Widget {
    pub id: u64,
    pub label: String,
}

pub struct WidgetFactory {
    prefix: String,
}

impl WidgetFactory {
    pub fn new(prefix: impl Into<String>) -> Self {
        WidgetFactory {
            prefix: prefix.into(),
        }
    }

    // Single-shot construction: takes everything at once, no fluent chaining.
    pub fn build(&self, id: u64, label: &str) -> Widget {
        Widget {
            id,
            label: format!("{}{}", self.prefix, label),
        }
    }
}
