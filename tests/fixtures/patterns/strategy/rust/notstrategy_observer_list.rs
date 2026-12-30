//! NEGATIVE (Observer overlap): holds a COLLECTION of trait objects, not a single strategy.
//! `Vec<Box<dyn Listener>>` fans out to many — this is Observer-shaped, NOT Strategy.

pub trait Listener {
    fn on_event(&self, event: &str);
}

pub struct LogListener;
impl Listener for LogListener {
    fn on_event(&self, event: &str) {
        let _ = event;
    }
}

pub struct MetricsListener;
impl Listener for MetricsListener {
    fn on_event(&self, event: &str) {
        let _ = event;
    }
}

/// NOT a strategy context: a Vec of trait objects, broadcast to all of them.
pub struct EventBus {
    listeners: Vec<Box<dyn Listener>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            listeners: Vec::new(),
        }
    }

    pub fn subscribe(&mut self, listener: Box<dyn Listener>) {
        self.listeners.push(listener);
    }

    pub fn publish(&self, event: &str) {
        for listener in &self.listeners {
            listener.on_event(event);
        }
    }
}
