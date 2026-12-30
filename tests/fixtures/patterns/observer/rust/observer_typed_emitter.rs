// True Observer: a typed event emitter keyed by event name, each key holding
// a collection of handler closures; on() registers, dispatch() iterates.

use std::collections::HashMap;

pub struct TypedEmitter {
    // (1) collection of callbacks (per event name)
    handlers: HashMap<String, Vec<Box<dyn Fn(&str)>>>,
}

impl TypedEmitter {
    pub fn new() -> Self {
        TypedEmitter {
            handlers: HashMap::new(),
        }
    }

    // (2) register method
    pub fn on<F>(&mut self, event: &str, handler: F)
    where
        F: Fn(&str) + 'static,
    {
        self.handlers
            .entry(event.to_string())
            .or_insert_with(Vec::new)
            .push(Box::new(handler));
    }

    // (3) notify method that iterates the collection for an event
    pub fn dispatch(&self, event: &str, payload: &str) {
        if let Some(list) = self.handlers.get(event) {
            for handler in list {
                handler(payload);
            }
        }
    }
}
