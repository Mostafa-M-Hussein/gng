//! Singleton: one instance per thread via thread_local!, accessed statically.

use std::cell::RefCell;

thread_local! {
    static CONTEXT: RefCell<RequestContext> = RefCell::new(RequestContext::seed());
}

pub struct RequestContext {
    trace_id: u64,
    depth: u32,
}

impl RequestContext {
    // Private seed constructor.
    fn seed() -> Self {
        RequestContext { trace_id: 0, depth: 0 }
    }

    /// Static accessor that operates on the single per-thread instance.
    pub fn with<R>(f: impl FnOnce(&mut RequestContext) -> R) -> R {
        CONTEXT.with(|c| f(&mut c.borrow_mut()))
    }

    pub fn current_trace() -> u64 {
        CONTEXT.with(|c| c.borrow().trace_id)
    }
}
