// NEGATIVE (Strategy-ish / callback hook): holds a SINGLE callback field,
// not a collection. notify() invokes the one callback. No collection => not Observer.

pub struct ProgressReporter {
    // single callback, NOT a collection
    on_progress: Box<dyn Fn(u32)>,
    total: u32,
}

impl ProgressReporter {
    pub fn new<F>(total: u32, on_progress: F) -> Self
    where
        F: Fn(u32) + 'static,
    {
        ProgressReporter {
            on_progress: Box::new(on_progress),
            total,
        }
    }

    // looks like notify, but there is no collection to iterate
    pub fn notify(&self, done: u32) {
        (self.on_progress)(done * 100 / self.total);
    }
}
