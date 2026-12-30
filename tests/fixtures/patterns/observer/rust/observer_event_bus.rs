// True Observer: EventBus holds a collection of trait-object observers,
// exposes a register method (subscribe), and a notify method that iterates.

pub trait Observer {
    fn on_event(&self, event: &str);
}

pub struct EventBus {
    // (1) collection of trait-objects
    observers: Vec<Box<dyn Observer>>,
    name: String,
}

impl EventBus {
    pub fn new(name: impl Into<String>) -> Self {
        EventBus {
            observers: Vec::new(),
            name: name.into(),
        }
    }

    // (2) register method
    pub fn subscribe(&mut self, observer: Box<dyn Observer>) {
        self.observers.push(observer);
    }

    // (3) notify method that iterates the collection
    pub fn notify(&self, event: &str) {
        for observer in &self.observers {
            observer.on_event(event);
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}
