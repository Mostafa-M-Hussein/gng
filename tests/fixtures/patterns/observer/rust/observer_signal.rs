// True Observer: a Signal storing a collection of closures (callbacks),
// connect() registers, emit() iterates and fires each callback.

pub struct Signal<T> {
    // (1) collection of callbacks
    slots: Vec<Box<dyn Fn(&T)>>,
}

impl<T> Signal<T> {
    pub fn new() -> Self {
        Signal { slots: Vec::new() }
    }

    // (2) register method (connect == subscribe/on)
    pub fn connect<F>(&mut self, slot: F)
    where
        F: Fn(&T) + 'static,
    {
        self.slots.push(Box::new(slot));
    }

    // (3) notify method that iterates
    pub fn emit(&self, value: &T) {
        for slot in &self.slots {
            slot(value);
        }
    }

    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }
}
